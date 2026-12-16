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
    tabs: impl IntoIterator<Item = (TabId, TabInfo<'a>)>,
    mut slot: Option<TabDropSlot>,
) -> Vec<(Option<TabId>, TabBarEntry<'a>)> {
    let mut entries = Vec::new();
    let dragged = slot.map(|preview| preview.dragged);
    for (id, tab) in tabs {
        if dragged == Some(id) {
            continue;
        }
        if slot.is_some_and(|preview| preview.before == Some(id)) {
            entries.push((None, TabBarEntry::DropSlot));
            slot = None;
        }
        entries.push((Some(id), TabBarEntry::Tab(tab)));
    }
    if slot.is_some() {
        entries.push((None, TabBarEntry::DropSlot));
    }
    entries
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
        crate::unpark_thread_if_started(&self.render.thread_handle);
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
        let entries = tab_bar_entries(
            tabs,
            Some(TabDropSlot {
                dragged: TabId(3),
                before: Some(TabId(2)),
            }),
        );
        assert!(matches!(
            entries.as_slice(),
            [
                (Some(TabId(1)), TabBarEntry::Tab(_)),
                (None, TabBarEntry::DropSlot),
                (Some(TabId(2)), TabBarEntry::Tab(_)),
            ]
        ));
    }
}

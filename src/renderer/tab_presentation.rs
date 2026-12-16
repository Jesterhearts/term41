use commands41::CommandLineView;
use renderer41::GutterPopup;
use renderer41::Overlays;
use renderer41::TabBarEntry;
use renderer41::TabBarHover;
use renderer41::TabContextMenu;
use renderer41::TabInfo;
use terminal41::TabActivity;

use crate::window_host::InputState;
use crate::window_host::TabDrag;
use crate::window_host::TabDropSlot;
use crate::window_host::TabId;
use crate::window_host::command_editor_view_for_input_tab;
use crate::window_host::tab_bar_entries;

pub(crate) struct TabBarPresentation {
    drag: Option<TabDrag>,
    drop_slot: Option<TabDropSlot>,
}

/// Hit-test inputs from the last successful presentation.
pub(crate) struct PresentedTabBar {
    pub(crate) surface_width: u32,
    pub(crate) cell_width: u32,
    pub(crate) cell_height: u32,
    pub(crate) slots: Vec<Option<TabId>>, // A drop slot has no tab to act on.
    pub(crate) has_dragged_tab: bool,
}

impl PresentedTabBar {
    pub(crate) fn new(
        surface_width: u32,
        cell_width: u32,
        cell_height: u32,
        slots: Vec<Option<TabId>>,
        entries: &[TabBarEntry<'_>],
    ) -> Self {
        Self {
            surface_width,
            cell_width,
            cell_height,
            slots,
            has_dragged_tab: entries
                .iter()
                .any(|entry| matches!(entry, TabBarEntry::Tab(tab) if tab.drag_left.is_some())),
        }
    }
}

impl TabBarPresentation {
    pub(crate) fn capture(state: &InputState) -> Self {
        Self {
            drag: state.tab_drag,
            drop_slot: state.tab_drop_slot,
        }
    }

    pub(crate) fn entries<'a>(
        &self,
        tabs: impl Iterator<Item = (TabId, Option<&'a str>, Option<&'a TabActivity>)>,
        displayed_tab: TabId,
        script_title: Option<&'a str>,
    ) -> (Vec<Option<TabId>>, Vec<TabBarEntry<'a>>) {
        tab_bar_entries(
            tabs.map(|(id, terminal_title, activity)| {
                let active = id == displayed_tab;
                let title = script_title
                    .filter(|_| active)
                    .or(terminal_title)
                    .unwrap_or("Shell");
                (
                    id,
                    TabInfo {
                        label: title,
                        active,
                        activity,
                        drag_left: self.drag.and_then(|drag| drag.left_for(id)),
                    },
                )
            }),
            self.drop_slot,
        )
        .into_iter()
        .unzip()
    }
}

pub(crate) struct InteractionPresentation {
    pub(crate) hovered_button: Option<TabBarHover>,
    pub(crate) tab_context_menu: Option<TabContextMenu>,
    pub(crate) gutter_popup: Option<GutterPopup>,
    pub(crate) command_editor: Option<CommandLineView>,
    pub(crate) overlays: Overlays,
}

impl InteractionPresentation {
    pub(crate) fn capture(
        state: &InputState,
        editing_tab: Option<TabId>,
    ) -> Self {
        Self {
            hovered_button: state.tab_bar_hover(),
            tab_context_menu: state.tab_context_menu.clone(),
            gutter_popup: state.gutter_popup.clone(),
            command_editor: editing_tab
                .and_then(|id| command_editor_view_for_input_tab(state, id))
                .cloned(),
            overlays: state.overlays(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_bar_uses_the_script_title_only_for_the_displayed_tab() {
        let [displayed, dragged, untitled, departing] = [TabId(1), TabId(2), TabId(3), TabId(4)];
        let state = InputState {
            tab_drag: Some(TabDrag {
                tab_id: dragged,
                grab_offset: 0.0,
                left: 80.0,
                in_bar: true,
            }),
            tab_drop_slot: Some(TabDropSlot {
                dragged: departing,
                before: Some(untitled),
            }),
            ..InputState::default()
        };
        let activity = TabActivity {
            state: terminal41::ActivityState::Working,
            progress: None,
            detail: None,
        };
        let tabs = [
            (displayed, Some("terminal title"), None),
            (dragged, Some("background title"), Some(&activity)),
            (untitled, None, None),
            (departing, Some("departing title"), None),
        ];
        let (slots, entries) = TabBarPresentation::capture(&state).entries(
            tabs.into_iter(),
            displayed,
            Some("script title"),
        );
        assert_eq!(
            slots,
            [Some(displayed), Some(dragged), None, Some(untitled)]
        );
        let [
            TabBarEntry::Tab(first),
            TabBarEntry::Tab(second),
            TabBarEntry::DropSlot,
            TabBarEntry::Tab(last),
        ] = entries.as_slice()
        else {
            panic!("expected the drop slot in front of the untitled tab");
        };
        assert_eq!((first.label, first.active), ("script title", true));
        assert_eq!((second.label, second.active), ("background title", false));
        assert_eq!(second.activity, Some(&activity));
        assert_eq!(second.drag_left, Some(80.0));
        assert_eq!((last.label, last.active), ("Shell", false));
    }
}

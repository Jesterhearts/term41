use super::TabId;

/// Number of cell widths reserved for each window control button.
pub(crate) const BUTTON_CELLS: f32 = 3.0;

/// Total width of the window control buttons in cell widths.
pub(crate) const BUTTONS_REGION_CELLS: f32 = BUTTON_CELLS * 3.0;

/// Minimum draggable space between the new tab button and window controls.
pub(crate) const MIN_TITLEBAR_DRAG_CELLS: f32 = BUTTON_CELLS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabBarHover {
    Tab(usize),
    NewTab,
    Minimize,
    Maximize,
    Close,
}

pub struct TabMenuItem {
    pub label: &'static str,
    pub action: TabMenuAction,
}

#[derive(Clone, Copy)]
pub enum TabMenuAction {
    NewTab,
    CloseTab,
    CloseOtherTabs,
    MoveTabToNewWindow,
}

pub const TAB_MENU_ITEMS: &[TabMenuItem] = &[
    TabMenuItem {
        label: "New tab",
        action: TabMenuAction::NewTab,
    },
    TabMenuItem {
        label: "Close tab",
        action: TabMenuAction::CloseTab,
    },
    TabMenuItem {
        label: "Close others",
        action: TabMenuAction::CloseOtherTabs,
    },
    TabMenuItem {
        label: "Move Tab to New Window",
        action: TabMenuAction::MoveTabToNewWindow,
    },
];

pub const TAB_MENU_WIDTH_CELLS: f32 = 24.0;

/// The content and placement of a tab in the title bar.
pub struct TabInfo<'a> {
    pub label: &'a str,
    pub active: bool,
    pub activity: Option<&'a terminal41::TabActivity>,
    /// Left edge in window pixels while the pointer is dragging the tab.
    pub drag_left: Option<f32>,
}

/// A tab bar entry occupies one slot, including a reserved drop position.
pub enum TabBarEntry<'a> {
    Tab(TabInfo<'a>),
    DropSlot,
}

/// State of the tab context popup while it is open.
#[derive(Clone)]
pub struct TabContextMenu {
    pub tab_id: TabId,
    /// Pixel position where the popup was opened.
    pub x: f32,
    pub hovered_item: Option<usize>,
}

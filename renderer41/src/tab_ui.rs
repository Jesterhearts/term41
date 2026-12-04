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
}

pub const TAB_MENU_ITEMS: &[TabMenuItem] = &[
    TabMenuItem { label: "New tab" },
    TabMenuItem { label: "Close tab" },
    TabMenuItem {
        label: "Close others",
    },
];

pub const TAB_MENU_WIDTH_CELLS: f32 = 16.0;

/// The content and placement of a tab in the title bar.
pub struct TabInfo<'a> {
    pub label: &'a str,
    pub active: bool,
    pub activity: Option<&'a terminal41::TabActivity>,
    /// Left edge in window pixels while the pointer is dragging the tab.
    pub drag_left: Option<f32>,
}

/// State of the tab context popup while it is open.
#[derive(Clone)]
pub struct TabContextMenu {
    pub tab_id: TabId,
    /// Pixel position where the popup was opened.
    pub x: f32,
    pub hovered_item: Option<usize>,
}

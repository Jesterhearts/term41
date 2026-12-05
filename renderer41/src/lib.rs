#![forbid(unsafe_code)]

//! Layout, text shaping, and UI state shared by both rendering backends.

use std::path::PathBuf;

pub mod card;
pub mod decorations;
pub mod frame_state;
mod gutter_popup;
pub mod layout;
pub mod overlay;
pub mod paint;
pub mod permissions;
mod tab_ui;
pub mod text;
mod ui_state;

pub use frame_state::CURSOR_BLINK_HALF_PERIOD;
pub use frame_state::should_suspend_terminal_area;
pub use gutter_popup::GUTTER_MENU_ITEMS;
pub use gutter_popup::GutterMenuItem;
pub use gutter_popup::GutterPopup;
pub use gutter_popup::POPUP_WIDTH_CELLS;
pub use gutter_popup::gutter_popup_origin;
pub use layout::compute_gutter_width;
pub use layout::fitted_cell_pitch;
pub use layout::ime_cursor_rect;
pub use paint::TAB_SPARK_INTERVAL;
pub use paint::TabBarLayout;
pub use paint::TabBarRegion;
pub use paint::activity_animates;
pub use paint::build_tab_bar_layout;
pub use paint::local_status_line_row;
pub use permissions::PermissionChoice;
pub use permissions::PermissionModal;
pub use permissions::permission_modal_button_at;
pub use tab_ui::TAB_MENU_ITEMS;
pub use tab_ui::TAB_MENU_WIDTH_CELLS;
pub use tab_ui::TabBarEntry;
pub use tab_ui::TabBarHover;
pub use tab_ui::TabContextMenu;
pub use tab_ui::TabInfo;
pub use tab_ui::TabMenuAction;
pub use tab_ui::TabMenuItem;
pub use ui_state::CommandPaletteView;
pub use ui_state::HistoryConfirmationModal;
pub use ui_state::HistoryDeletionRow;
pub use ui_state::HistoryDeletionView;
pub use ui_state::Overlays;
pub use ui_state::PreeditState;
pub use ui_state::RecordingPopup;
pub use ui_state::Toast;

/// Stable identifier for a tab. The host assigns IDs and does not reuse them,
/// so cached content stays associated with the session that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(pub u64);

impl From<TabId> for u64 {
    fn from(val: TabId) -> Self {
        val.0
    }
}

/// Where the GPU backend saves the background used by the software presenter.
pub fn startup_snapshot_path() -> Option<PathBuf> {
    config41::data_dir_path().map(|dir| dir.join("startup_background_.png"))
}

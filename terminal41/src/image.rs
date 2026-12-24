//! Image protocol helpers and placement types used by the terminal.

mod sixel;

pub(crate) use sixel::SixelPlan;
pub(crate) use sixel::render_sixel;
pub(crate) use sixel::sixel_plan;

pub use crate::screen::placement::ImageCellFit;
pub use crate::screen::placement::ItermCellFit;
pub use crate::screen::placement::PlacedImage;
pub use crate::screen::placement::VisibleImage;
pub use crate::screen::placement::is_kitty_unicode_placeholder_cell;
pub(crate) use crate::screen::placement::*;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PendingKittyRoot {
    /// `Some(0)` means the transmission displays an unnamed placement.
    pub(crate) placement_id: Option<u32>,
}

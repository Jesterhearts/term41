//! Image protocol helpers and placement types used by the terminal.

mod layout;
mod sixel;

pub use layout::ItermCellFit;
pub(crate) use layout::*;
pub(crate) use sixel::SixelPlan;
pub(crate) use sixel::render_sixel;
pub(crate) use sixel::sixel_plan;

pub use crate::screen::placement::ImageCellFit;
pub use crate::screen::placement::PlacedImage;
pub use crate::screen::placement::VisibleImage;
pub use crate::screen::placement::is_kitty_unicode_placeholder_cell;
pub(crate) use crate::screen::placement::*;

/// iTerm geometry and clipping history for one placement.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ItermPlacementState {
    geometry: Option<ItermPlacementGeometry>,
    pub(crate) cell_height: u32,
    pub(crate) clipped_top_px: u32,
    pub(crate) clip_rows: Option<usize>,
    trimmed_rows: u32,
    crop: Option<(u32, u32)>,
}

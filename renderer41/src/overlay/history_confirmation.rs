use unicode_segmentation::UnicodeSegmentation;

use super::Overlay;
use crate::HistoryConfirmationModal;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::layout::truncate_command_label;
use crate::text::chrome_grapheme_width;

pub fn history_confirmation_modal(
    modal: &HistoryConfirmationModal,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    let surface_cols = (surface_w / layout.cell_w) as usize;
    if surface_cols == 0 {
        return overlay;
    }
    let title_cells: usize = modal.title.graphemes(true).map(chrome_grapheme_width).sum();
    let message_cells: usize = modal
        .message
        .graphemes(true)
        .map(chrome_grapheme_width)
        .sum();
    let width_cells = title_cells
        .max(message_cells)
        .saturating_add(4)
        .clamp(36, 88)
        .min(surface_cols);
    let panel_w = width_cells as f32 * layout.cell_w;
    let panel_h = 6.0 * layout.cell_h;
    let panel_x = ((surface_w - panel_w) * 0.5).max(0.0);
    let panel_y = ((surface_h - panel_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);
    let panel = (panel_x, panel_y, panel_w, panel_h);

    let text_fg = style.text;
    let hint_fg = style.muted;
    overlay.card(panel, style);

    let text_cells = width_cells.saturating_sub(4);
    let title = truncate_command_label(&modal.title, text_cells);
    let message = truncate_command_label(&modal.message, text_cells);
    let hint = truncate_command_label("[enter] confirm   [esc] cancel", width_cells);
    overlay.centered_label(&title, panel, panel_y + layout.cell_h, layout, text_fg);
    overlay.centered_label(
        &message,
        panel,
        panel_y + 2.0 * layout.cell_h,
        layout,
        hint_fg,
    );
    overlay.centered_label(&hint, panel, panel_y + 4.0 * layout.cell_h, layout, hint_fg);
    overlay
}

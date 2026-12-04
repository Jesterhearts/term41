use unicode_segmentation::UnicodeSegmentation;

use super::Overlay;
use crate::HistoryConfirmationModal;
use crate::card::CardStyle;
use crate::layout::FrameLayout;

pub fn history_confirmation_modal(
    modal: &HistoryConfirmationModal,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    let surface_cols = (surface_w / layout.cell_w).floor().max(1.0) as usize;
    let title_cells = modal.title.graphemes(true).count();
    let message_cells = modal.message.graphemes(true).count();
    let width_cells = title_cells
        .max(message_cells)
        .saturating_add(4)
        .clamp(36, 88)
        .min(surface_cols)
        .max(1);
    let panel_w = width_cells as f32 * layout.cell_w;
    let panel_h = 6.0 * layout.cell_h;
    let panel_x = ((surface_w - panel_w) * 0.5).max(0.0);
    let panel_y = ((surface_h - panel_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);
    let panel = (panel_x, panel_y, panel_w, panel_h);

    let text_fg = style.text;
    let hint_fg = style.muted;
    overlay.card(panel, style);

    let text_cells = width_cells.saturating_sub(4);
    let title: String = modal.title.graphemes(true).take(text_cells).collect();
    let message: String = modal.message.graphemes(true).take(text_cells).collect();
    overlay.centered_label(&title, panel, panel_y + layout.cell_h, layout, text_fg);
    overlay.centered_label(
        &message,
        panel,
        panel_y + 2.0 * layout.cell_h,
        layout,
        hint_fg,
    );
    overlay.centered_label(
        "[enter] confirm   [esc] cancel",
        panel,
        panel_y + 4.0 * layout.cell_h,
        layout,
        hint_fg,
    );
    overlay
}

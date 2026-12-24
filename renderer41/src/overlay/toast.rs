use super::Overlay;
use crate::Toast;
use crate::card::CardStyle;
use crate::card::card_gap;
use crate::layout::FrameLayout;

pub fn toast(
    toast: &Toast,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let gap = card_gap(layout.cell_h);
    let available_w = surface_w - layout.gutter_px;
    let right_gap = gap.min((available_w - 3.0 * layout.cell_w).max(0.0));
    let card_space = available_w - right_gap;
    if card_space <= 0.0 {
        return overlay;
    }
    let padding = layout
        .cell_w
        .min((card_space - layout.cell_w).max(0.0) * 0.5);
    let max_cells = ((card_space - 2.0 * padding) / layout.cell_w) as usize;
    let cells = super::truncated_cells(fonts, &toast.text, max_cells.min(98));
    if cells.is_empty() {
        return overlay;
    }
    let popup_w = cells.len() as f32 * layout.cell_w + 2.0 * padding;
    let available_h = surface_h - layout.tab_bar_h;
    let vertical_padding = layout
        .cell_h
        .min((available_h - layout.cell_h).max(0.0) * 0.5);
    let popup_h = layout.cell_h + 2.0 * vertical_padding;
    let popup_x = surface_w - right_gap - popup_w;
    let popup_y = (surface_h - gap - popup_h).max(layout.tab_bar_h);
    overlay.card((popup_x, popup_y, popup_w, popup_h), style);

    overlay.labels.push(super::Label {
        cells,
        x: popup_x + padding,
        y: popup_y + vertical_padding,
        color: style.text,
        round_y_up: false,
        text_band: None,
    });
    overlay
}

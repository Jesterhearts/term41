use super::Overlay;
use crate::RecordingPopup;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::layout::truncate_command_label;
use crate::text::chrome_cells;

pub fn recording_popup(
    popup: &RecordingPopup,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    if popup.lines.is_empty() {
        return overlay;
    }

    let margin_x = layout.cell_w;
    let margin_y = layout.cell_h * 0.5;
    let available_w = surface_w - layout.gutter_px;
    let max_cells = ((available_w - 2.0 * margin_x) / layout.cell_w) as usize;
    if max_cells == 0 {
        return overlay;
    }
    let lines: Vec<_> = popup
        .lines
        .iter()
        .map(|line| chrome_cells(&truncate_command_label(line, max_cells), max_cells))
        .collect();
    let width_cells = lines.iter().map(Vec::len).max().unwrap_or(1);
    let popup_w = (width_cells as f32 + 2.0) * layout.cell_w;
    let popup_h = popup.lines.len() as f32 * layout.cell_h + margin_y * 2.0;
    let popup_x = ((surface_w - popup_w) * 0.5).max(layout.gutter_px);
    let popup_y = ((surface_h - popup_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);

    let text_fg = style.text;
    overlay.card((popup_x, popup_y, popup_w, popup_h), style);

    for (i, cells) in lines.into_iter().enumerate() {
        overlay.labels.push(super::Label {
            cells,
            x: popup_x + margin_x,
            y: popup_y + margin_y + i as f32 * layout.cell_h,
            color: text_fg,
            round_y_up: false,
        });
    }
    overlay
}

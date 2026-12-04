use super::Overlay;
use crate::RecordingPopup;
use crate::card::CardStyle;
use crate::layout::FrameLayout;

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
    let max_chars = popup
        .lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(1);
    let popup_w = (max_chars as f32 + 2.0) * layout.cell_w;
    let popup_h = popup.lines.len() as f32 * layout.cell_h + margin_y * 2.0;
    let popup_x = ((surface_w - popup_w) * 0.5).max(layout.gutter_px);
    let popup_y = ((surface_h - popup_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);

    let text_fg = style.text;
    overlay.card((popup_x, popup_y, popup_w, popup_h), style);

    for (i, line) in popup.lines.iter().enumerate() {
        overlay.label(
            line,
            popup_x + margin_x,
            popup_y + margin_y + i as f32 * layout.cell_h,
            text_fg,
        );
    }
    overlay
}

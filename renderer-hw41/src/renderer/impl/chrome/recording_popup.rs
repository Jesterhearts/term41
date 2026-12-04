use renderer41::card::CardStyle;

use super::super::*;
use super::popup::push_card;

pub(in crate::renderer::r#impl) fn render_recording_popup(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    popup: &RecordingPopup,
    layout: &FrameLayout,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    if popup.lines.is_empty() {
        return;
    }

    let baseline = font_system.baseline_offset();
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
    let surface_w = renderer.surface_config.width as f32;
    let surface_h = renderer.surface_config.height as f32;
    let popup_x = ((surface_w - popup_w) * 0.5).max(layout.gutter_px);
    let popup_y = ((surface_h - popup_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);

    let text_fg = pack_color(&style.text, 255);
    push_card(
        (popup_x, popup_y, popup_w, popup_h),
        style,
        bg_vertices,
        bg_indices,
    );

    for (i, line) in popup.lines.iter().enumerate() {
        super::shape_popup_line(
            renderer,
            font_system,
            line,
            popup_x + margin_x,
            popup_y + margin_y + i as f32 * layout.cell_h,
            baseline,
            layout.cell_w,
            layout.cell_h,
            text_fg,
            fg,
        );
    }
}

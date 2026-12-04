use renderer41::card::CardStyle;
use renderer41::card::card_gap;

use super::super::*;
use super::popup::push_card;

pub(in crate::renderer::r#impl) fn render_toast(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    toast: &Toast,
    layout: &FrameLayout,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let text_chars = toast.text.chars().count();
    if text_chars == 0 {
        return;
    }

    let surface_w = renderer.surface_config.width as f32;
    let surface_h = renderer.surface_config.height as f32;
    let gap = card_gap(layout.cell_h);
    let available_w = surface_w - layout.gutter_px;
    let right_gap = gap.min((available_w - 3.0 * layout.cell_w).max(0.0));
    let card_space = available_w - right_gap;
    if card_space <= 0.0 {
        return;
    }
    let padding = layout
        .cell_w
        .min((card_space - layout.cell_w).max(0.0) * 0.5);
    let text_cells = ((card_space - 2.0 * padding) / layout.cell_w).max(1.0) as usize;
    let visible_chars = text_chars.min(text_cells).min(98);
    let text: String = toast.text.chars().take(visible_chars).collect();
    let popup_w = (visible_chars as f32 * layout.cell_w + 2.0 * padding).min(card_space);
    let popup_h = 3.0 * layout.cell_h;
    let popup_x = surface_w - right_gap - popup_w;
    let popup_y = (surface_h - gap - popup_h).max(layout.tab_bar_h);
    push_card(
        (popup_x, popup_y, popup_w, popup_h),
        style,
        bg_vertices,
        bg_indices,
    );

    super::shape_popup_line(
        renderer,
        font_system,
        &text,
        popup_x + padding,
        popup_y + layout.cell_h,
        font_system.baseline_offset(),
        layout.cell_w,
        layout.cell_h,
        pack_color(&style.text, 255),
        fg,
    );
}

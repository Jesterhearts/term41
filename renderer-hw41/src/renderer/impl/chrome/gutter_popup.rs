use renderer41::card::CardStyle;

use super::super::*;
use super::popup::push_card;
use super::popup::push_card_item;

/// Paint the gutter popup with an optional duration header
/// and four action items, one per row. The hovered item gets a brighter
/// background so the user sees where their click will land.
pub(in crate::renderer::r#impl) fn render_gutter_popup(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    popup: &GutterPopup,
    gutter_px: f32,
    cell_w: f32,
    cell_h: f32,
    tab_bar_h: f32,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let baseline = font_system.baseline_offset();
    let surface_h = renderer.surface_config.height as f32;

    let header_rows = if popup.duration_text.is_some() { 1 } else { 0 };
    let total_rows = header_rows + GUTTER_MENU_ITEMS.len();
    let popup_w = cell_w * POPUP_WIDTH_CELLS;
    let popup_h = total_rows as f32 * cell_h;
    let (popup_x, popup_y) = gutter_popup_origin(
        popup,
        popup_w,
        popup_h,
        cell_w,
        tab_bar_h,
        gutter_px,
        renderer.surface_config.width as f32,
        surface_h,
    );

    push_card(
        (popup_x, popup_y, popup_w, popup_h),
        style,
        bg_vertices,
        bg_indices,
    );

    let margin = cell_w * 0.5;
    let max_chars = ((popup_w - margin * 2.0) / cell_w).max(1.0) as usize;

    // Duration header.
    if let Some(ref dur) = popup.duration_text {
        let label: String = dur.chars().take(max_chars).collect();
        let dim_fg = pack_color(&style.muted, 255);
        super::shape_popup_line(
            renderer,
            font_system,
            &label,
            popup_x + margin,
            popup_y,
            baseline,
            cell_w,
            cell_h,
            dim_fg,
            fg,
        );
    }

    // Menu items.
    let normal_fg = pack_color(&style.text, 255);

    for (i, item) in GUTTER_MENU_ITEMS.iter().enumerate() {
        let row_y = popup_y + (header_rows + i) as f32 * cell_h;

        // Hover highlight.
        if popup.hovered_item == Some(i) {
            push_card_item(
                (popup_x, row_y, popup_w, cell_h),
                style,
                style.highlight,
                bg_vertices,
                bg_indices,
            );
        }

        let label: String = item.label.chars().take(max_chars).collect();
        super::shape_popup_line(
            renderer,
            font_system,
            &label,
            popup_x + margin,
            row_y,
            baseline,
            cell_w,
            cell_h,
            normal_fg,
            fg,
        );
    }
}

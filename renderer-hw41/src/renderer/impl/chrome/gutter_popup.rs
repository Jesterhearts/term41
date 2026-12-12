use renderer41::GutterPopupLayout;
use renderer41::card::CardStyle;

use super::super::*;
use super::popup::push_card;
use super::popup::push_card_item;

/// Paint the gutter popup with an optional duration header
/// and its action items, one per row. The hovered item gets a brighter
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
    let layout = GutterPopupLayout::new(
        popup,
        (cell_w, cell_h),
        tab_bar_h,
        gutter_px,
        (
            renderer.surface_config.width as f32,
            renderer.surface_config.height as f32,
        ),
    );
    push_card(layout.bounds(), style, bg_vertices, bg_indices);

    let text_x = layout.text_x();
    let max_chars = layout.max_label_chars();

    // Duration header.
    if let Some(ref dur) = popup.duration_text {
        let label: String = dur.chars().take(max_chars).collect();
        let dim_fg = pack_color(&style.muted, 255);
        super::shape_popup_line(
            renderer,
            font_system,
            &label,
            text_x,
            layout.bounds().1,
            baseline,
            cell_w,
            cell_h,
            dim_fg,
            fg,
        );
    }

    // Menu items.
    let normal_fg = pack_color(&style.text, 255);

    for (i, (item, bounds)) in layout.item_rows().enumerate() {
        // Hover highlight.
        if popup.hovered_item == Some(i) {
            push_card_item(bounds, style, style.highlight, bg_vertices, bg_indices);
        }

        let label: String = item.label.chars().take(max_chars).collect();
        super::shape_popup_line(
            renderer,
            font_system,
            &label,
            text_x,
            bounds.1,
            baseline,
            cell_w,
            cell_h,
            normal_fg,
            fg,
        );
    }
}

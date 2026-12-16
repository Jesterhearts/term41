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
    for row in layout.paint_rows(style) {
        if row.highlighted {
            push_card_item(row.bounds, style, style.highlight, bg_vertices, bg_indices);
        }

        super::shape_popup_line(
            renderer,
            font_system,
            row.label,
            text_x,
            row.bounds.1,
            baseline,
            cell_w,
            row.bounds.3,
            pack_color(&row.text_color, 255),
            fg,
        );
    }
}

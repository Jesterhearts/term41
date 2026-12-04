use renderer41::card::CardStyle;

use super::super::*;
use super::popup::push_card;
use super::popup::push_card_item;

pub(in crate::renderer::r#impl) fn render_command_palette(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    palette_view: &CommandPaletteView,
    layout: &FrameLayout,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let surface_w = renderer.surface_config.width as f32;
    let surface_h = renderer.surface_config.height as f32;
    let surface_cols = (surface_w / layout.cell_w).floor().max(1.0) as usize;
    let max_label_cells = palette_view
        .labels
        .iter()
        .map(|label| label.graphemes(true).count())
        .max()
        .unwrap_or(0);
    let max_text_cells = max_label_cells.max(palette_view.query.graphemes(true).count());
    let width_cells = (max_text_cells + 2).clamp(28, 64).min(surface_cols);
    let text_cells = width_cells.saturating_sub(2);
    let panel_w = width_cells as f32 * layout.cell_w;
    let panel_x = ((surface_w - panel_w) * 0.5).floor().max(0.0);
    let panel_y = layout.tab_bar_h + 3.0 * layout.cell_h;
    if panel_y >= surface_h {
        return;
    }

    let available_rows = ((surface_h - panel_y) / layout.cell_h).floor().max(1.0) as usize;
    let visible_rows = palette_view
        .labels
        .len()
        .min(available_rows.saturating_sub(3));
    let selected = palette_view
        .selected
        .min(palette_view.labels.len().saturating_sub(1));
    let first_row = selected
        .saturating_add(1)
        .saturating_sub(visible_rows)
        .min(palette_view.labels.len().saturating_sub(visible_rows));
    let panel_h = (visible_rows + 3) as f32 * layout.cell_h;

    let text_fg = pack_color(&style.text, 255);
    push_card(
        (panel_x, panel_y, panel_w, panel_h),
        style,
        bg_vertices,
        bg_indices,
    );
    push_card_item(
        (panel_x, panel_y + layout.cell_h, panel_w, layout.cell_h),
        style,
        style.control,
        bg_vertices,
        bg_indices,
    );

    let query: String = palette_view
        .query
        .graphemes(true)
        .take(text_cells)
        .collect();
    super::shape_popup_line(
        renderer,
        font_system,
        &query,
        panel_x + layout.cell_w,
        panel_y + layout.cell_h,
        layout.baseline,
        layout.cell_w,
        layout.cell_h,
        text_fg,
        fg,
    );
    let query_cells = palette_view.query.graphemes(true).count().min(text_cells);
    push_rect(
        panel_x + layout.cell_w + query_cells as f32 * layout.cell_w,
        panel_y + layout.cell_h + 2.0,
        1.0,
        (layout.cell_h - 4.0).max(1.0),
        text_fg,
        bg_vertices,
        bg_indices,
    );

    for (visible_idx, (item_idx, label)) in palette_view
        .labels
        .iter()
        .enumerate()
        .skip(first_row)
        .take(visible_rows)
        .enumerate()
    {
        let row_y = panel_y + (visible_idx + 2) as f32 * layout.cell_h;
        if item_idx == selected {
            push_card_item(
                (panel_x, row_y, panel_w, layout.cell_h),
                style,
                style.highlight,
                bg_vertices,
                bg_indices,
            );
        }

        let text: String = label.graphemes(true).take(text_cells).collect();
        super::shape_popup_line(
            renderer,
            font_system,
            &text,
            panel_x + layout.cell_w,
            row_y,
            layout.baseline,
            layout.cell_w,
            layout.cell_h,
            text_fg,
            fg,
        );
    }
}

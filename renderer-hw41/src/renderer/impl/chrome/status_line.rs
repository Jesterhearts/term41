use super::super::*;

pub(in crate::renderer::r#impl) fn render_status_line_chrome(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let Some(row) = snap.status_line_row else {
        return;
    };
    let y = snapshot_row_y(row, snap, layout);
    let border = pack_color(&snap.palette.status_line_fg, 255);
    let left = 0.0;
    let width = renderer.surface_config.width as f32;
    let thickness = renderer41::layout::status_border_thickness(layout.cell_h);
    push_rect(left, y, width, thickness, border, bg_vertices, bg_indices);
    push_rect(
        left,
        y + layout.cell_h - thickness,
        width,
        thickness,
        border,
        bg_vertices,
        bg_indices,
    );
    push_rect(
        left,
        y,
        thickness,
        layout.cell_h,
        border,
        bg_vertices,
        bg_indices,
    );
    push_rect(
        left + width - thickness,
        y,
        thickness,
        layout.cell_h,
        border,
        bg_vertices,
        bg_indices,
    );

    if layout.gutter_px <= 0.0 {
        return;
    }

    let row = status_line_label_row("⟫", &snap.palette);
    let shaped = font_system.shape_row(&row.cells, &row.attrs);
    let baseline = font_system.baseline_offset();
    let cell_w = font_system.cell_width as f32;
    let marker_x = ((layout.gutter_px - cell_w) * 0.5).max(0.0);
    let [red, green, blue, _] = border.to_be_bytes();

    for sg in &shaped {
        let slot = match renderer.glyph_atlas.ensure_cached(
            &renderer.device,
            &renderer.queue,
            font_system,
            sg.font_index,
            sg.glyph_id,
            sg.cells_wide,
            false,
            None,
            [red, green, blue],
            sg.x_scale,
        ) {
            Some(e) => e,
            None => continue,
        };
        if slot.is_empty() {
            continue;
        }
        let gx = marker_x + sg.col as f32 * cell_w + slot.bearing_x as f32 + sg.x_offset;
        let gy = y + baseline - slot.bearing_y as f32 - sg.y_offset;
        super::super::geometry::push_label_quad(fg, slot, gx.floor(), gy.floor(), border);
    }
}

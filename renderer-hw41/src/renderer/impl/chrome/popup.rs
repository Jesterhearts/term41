use renderer41::card::CardPaint;
use renderer41::card::CardStyle;
use renderer41::card::card_item_paint;
use renderer41::card::card_paint;

use super::super::*;

pub(in crate::renderer::r#impl) fn render_overlay(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    overlay: renderer41::overlay::Overlay,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    push_card_paint(overlay.rects, bg_vertices, bg_indices);
    for label in overlay.labels {
        render_label_cells(
            renderer,
            font_system,
            &label.cells,
            label.x,
            label.y,
            layout.baseline,
            layout.cell_w,
            pack_color(&label.color, 255),
            label.round_y_up,
            fg,
        );
    }
}

/// Shape a single line of popup text and push its glyph quads.
pub(in crate::renderer::r#impl) fn shape_popup_line(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    text: &str,
    x: f32,
    y: f32,
    baseline: f32,
    cell_w: f32,
    _cell_h: f32,
    color: u32,
    fg: &mut FgGeometry,
) {
    let cells: Vec<smol_str::SmolStr> = text
        .chars()
        .map(|c| {
            let mut buf = [0u8; 4];
            smol_str::SmolStr::new_inline(c.encode_utf8(&mut buf))
        })
        .collect();
    render_label_cells(
        renderer,
        font_system,
        &cells,
        x,
        y,
        baseline,
        cell_w,
        color,
        false,
        fg,
    );
}

fn render_label_cells(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    cells: &[SmolStr],
    x: f32,
    y: f32,
    baseline: f32,
    cell_w: f32,
    color: u32,
    round_y_up: bool,
    fg: &mut FgGeometry,
) {
    let attrs = vec![CellAttrs::default(); cells.len()];
    let shaped = font_system.shape_row(cells, &attrs);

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
        ) {
            Some(e) => e,
            None => continue,
        };
        if slot.is_empty() {
            continue;
        }

        let sx = slot.x();
        let sy = slot.y();
        let sw = slot.width();
        let sh = slot.height();

        let gx = x + sg.col as f32 * cell_w + slot.bearing_x as f32 + sg.x_offset;
        let gx = gx.floor();

        let gy = y + baseline - slot.bearing_y as f32 - sg.y_offset;
        let gy = if round_y_up { gy.ceil() } else { gy.floor() };

        let gw = sw as f32;
        let gh = sh as f32;
        let flags: u32 = if slot.is_color { 1 } else { 0 };

        push_fg_quad(
            fg,
            slot.page_index,
            [
                FgVertex {
                    pos: [gx, gy],
                    uv: [sx as f32, sy as f32],
                    color,
                    flags,
                },
                FgVertex {
                    pos: [gx + gw, gy],
                    uv: [(sx + sw) as f32, sy as f32],
                    color,
                    flags,
                },
                FgVertex {
                    pos: [gx, gy + gh],
                    uv: [sx as f32, (sy + sh) as f32],
                    color,
                    flags,
                },
                FgVertex {
                    pos: [gx + gw, gy + gh],
                    uv: [(sx + sw) as f32, (sy + sh) as f32],
                    color,
                    flags,
                },
            ],
        );
    }
}

pub(super) fn push_card(
    panel: (f32, f32, f32, f32),
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
) {
    push_card_paint(card_paint(panel, style), bg_vertices, bg_indices);
}

pub(super) fn push_card_item(
    rect: (f32, f32, f32, f32),
    style: &CardStyle,
    color: Srgb<u8>,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
) {
    push_card_paint(card_item_paint(rect, style, color), bg_vertices, bg_indices);
}

fn push_card_paint(
    paint: Vec<CardPaint>,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
) {
    for CardPaint {
        rect: (x, y, w, h),
        color,
        alpha,
    } in paint
    {
        push_rect(
            x,
            y,
            w,
            h,
            pack_color(&color, alpha),
            bg_vertices,
            bg_indices,
        );
    }
}

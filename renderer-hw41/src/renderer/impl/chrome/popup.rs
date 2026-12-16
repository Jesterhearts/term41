use renderer41::card::CardPaint;
use renderer41::card::CardStyle;
use renderer41::card::card_item_paint;
use renderer41::card::card_paint;

use super::super::*;

/// Returns whether every glyph that needed a quad had an atlas slot.
pub(in crate::renderer::r#impl) fn render_overlay(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    overlay: renderer41::overlay::Overlay,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) -> bool {
    push_card_paint(overlay.rects, bg_vertices, bg_indices);
    let mut text_complete = true;
    for label in overlay.labels {
        text_complete &= render_banded_overlay_label(
            renderer,
            font_system,
            &label,
            layout,
            overlay.text_band,
            fg,
        );
    }
    text_complete
}

pub(super) fn render_overlay_label(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    label: &renderer41::overlay::Label,
    layout: &FrameLayout,
    fg: &mut FgGeometry,
) {
    render_banded_overlay_label(renderer, font_system, label, layout, None, fg);
}

fn render_banded_overlay_label(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    label: &renderer41::overlay::Label,
    layout: &FrameLayout,
    text_band: Option<(f32, f32)>,
    fg: &mut FgGeometry,
) -> bool {
    render_label_cells(
        &mut renderer.glyph_atlas,
        &renderer.device,
        &renderer.queue,
        font_system,
        &label.cells,
        label.x,
        label.y,
        layout.baseline,
        layout.cell_w,
        pack_color(&label.color, 255),
        label.round_y_up,
        text_band,
        fg,
    )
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
        &mut renderer.glyph_atlas,
        &renderer.device,
        &renderer.queue,
        font_system,
        &cells,
        x,
        y,
        baseline,
        cell_w,
        color,
        false,
        None,
        fg,
    );
}

fn render_label_cells(
    glyph_atlas: &mut GlyphAtlas,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    font_system: &mut FontSystem,
    cells: &[SmolStr],
    x: f32,
    y: f32,
    baseline: f32,
    cell_w: f32,
    color: u32,
    round_y_up: bool,
    text_band: Option<(f32, f32)>,
    fg: &mut FgGeometry,
) -> bool {
    let attrs = vec![CellAttrs::default(); cells.len()];
    let shaped = font_system.shape_row(cells, &attrs);
    let [red, green, blue, _] = color.to_be_bytes();

    let mut text_complete = true;
    for sg in &shaped {
        let request = font41::GlyphRasterRequest::unscaled(sg, [red, green, blue]);
        let slot = match glyph_atlas.ensure_cached(device, queue, font_system, request) {
            Ok(slot) => slot,
            Err(AtlasMiss::TooLarge) => {
                text_complete = false;
                continue;
            }
            Err(AtlasMiss::Pinned) => {
                // A full cache can reject even a space before it is rasterized.
                // An empty raster needs no quad.
                text_complete = text_complete && {
                    let glyph = request.rasterize(font_system);
                    glyph.width == 0 || glyph.height == 0
                };
                continue;
            }
        };
        if slot.is_empty() {
            continue;
        }

        let gx = x + sg.col as f32 * cell_w + slot.bearing_x as f32 + sg.x_offset;
        let gx = gx.floor();

        let offset = baseline - slot.bearing_y as f32 - sg.y_offset;
        if let Some(band) = text_band {
            let v = slot.y() as f32;
            let Some((y, v)) = renderer41::text::overlay_glyph_y(
                offset,
                v..v + slot.height() as f32,
                band,
                font_system.cell_height as f32,
            ) else {
                continue;
            };
            let u = slot.x() as f32;
            let right = gx + slot.width() as f32;
            super::super::geometry::push_fg_quad(
                fg,
                slot.page_index,
                [[gx, y.start], [right, y.start], [gx, y.end], [right, y.end]],
                [u, v.start, u + slot.width() as f32, v.end],
                color,
                slot.is_color,
            );
        } else {
            let gy = y + offset;
            let gy = if round_y_up { gy.ceil() } else { gy.floor() };
            super::super::geometry::push_label_quad(fg, slot, gx, gy, color);
        }
    }
    text_complete
}

#[cfg(test)]
#[test]
#[ignore = "requires a graphics adapter"]
fn atlas_pressure_preserves_label_spacing() {
    let (device, queue) = crate::graphics_device();
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let atlas = GlyphAtlas::new(&device);
    let mut full = atlas.share_empty_with_capacity(1);
    let mut unrestricted = GlyphAtlas::new(&device);
    let cells = ["A", " ", "A"].map(SmolStr::new);
    let cell_w = fonts.cell_width as f32;
    let mut render = |atlas: &mut GlyphAtlas| {
        atlas.begin_frame(0);
        let mut fg = FgGeometry::default();
        assert!(render_label_cells(
            atlas,
            &device,
            &queue,
            &mut fonts,
            &cells,
            0.0,
            0.0,
            12.0,
            cell_w,
            u32::MAX,
            false,
            None,
            &mut fg,
        ));
        queue.submit([]);
        atlas.end_frame();
        fg.batches
            .into_iter()
            .flat_map(|batch| batch.vertices)
            .map(|vertex| vertex.pos)
            .collect::<Vec<_>>()
    };
    let expected = render(&mut unrestricted);
    assert_eq!(expected.len(), 8);
    assert_eq!(expected[4][0] - expected[0][0], 2.0 * cell_w);
    assert_eq!(render(&mut full), expected);
}

#[cfg(test)]
#[test]
#[ignore = "requires a graphics adapter"]
fn gpu_toast_shapes_the_truncated_wide_path() {
    let (device, queue) = crate::graphics_device();
    let mut atlas = GlyphAtlas::new(&device);
    let mut fonts = FontSystem::new(None, 16.0, 1);
    atlas.begin_frame(0);
    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 12.0,
        gutter_px: 0.0,
        tab_bar_h: 24.0,
        block_y_offset: 0.0,
        sticky_prompt_at_top: false,
    };
    let style = CardStyle::new(&ColorPalette::default(), layout.cell_h);
    let mut shape = |text| {
        let overlay = renderer41::overlay::toast(
            &renderer41::Toast { text },
            &layout,
            &style,
            (56.0, 120.0),
            &mut fonts,
        );
        let label = &overlay.labels[0];
        let mut geometry = FgGeometry::default();
        render_label_cells(
            &mut atlas,
            &device,
            &queue,
            &mut fonts,
            &label.cells,
            label.x,
            label.y,
            layout.baseline,
            layout.cell_w,
            pack_color(&label.color, 255),
            label.round_y_up,
            overlay.text_band,
            &mut geometry,
        );
        geometry
            .batches
            .into_iter()
            .flat_map(|batch| batch.vertices)
            .map(|vertex| vertex.pos)
            .collect::<Vec<_>>()
    };
    let vertices = shape(format!("/{}.rec", "\u{754c}".repeat(24)));
    assert!(!vertices.is_empty());
    assert_eq!(vertices, shape("/\u{754c}\u{2026}".to_owned()));
    queue.submit([]);
    atlas.end_frame();
}

#[cfg(test)]
#[test]
#[ignore = "requires a graphics adapter"]
fn gpu_shapes_the_last_page_of_long_permission_details() {
    let (device, queue) = crate::graphics_device();
    let mut atlas = GlyphAtlas::new(&device);
    let mut fonts = FontSystem::new(None, 16.0, 1);
    atlas.begin_frame(0);
    let surface = (640.0, 320.0);
    let layout = FrameLayout::new(&fonts, 0, true, surface.1 as u32);
    let geometry = renderer41::card::ConsentGeometry {
        cell: (layout.cell_w, layout.cell_h),
        surface,
        tab_bar_h: layout.tab_bar_h,
    };
    let mut modal = renderer41::PermissionModal::new(format!(
        "Open link in browser\nhttps://example.test/{}REVIEW",
        "x".repeat(4000)
    ));
    let first = renderer41::overlay::permission_modal(&modal, &layout, surface, &mut fonts);
    assert!(
        !first
            .labels
            .iter()
            .any(|label| label.cells.concat() == "[y]es")
    );
    let now = std::time::Instant::now();
    let (_, pages) = modal.layout(geometry).page.unwrap();
    assert!(pages > 1);
    for _ in 1..pages {
        modal.acknowledge_if_readable(geometry, now);
        assert!(modal.navigate(geometry, true, now));
    }
    let last = renderer41::overlay::permission_modal(&modal, &layout, surface, &mut fonts);
    for target in ["REVIEW", "[y]es"] {
        let label = last
            .labels
            .iter()
            .find(|label| label.cells.concat().ends_with(target))
            .unwrap();
        let mut fg = FgGeometry::default();
        render_label_cells(
            &mut atlas,
            &device,
            &queue,
            &mut fonts,
            &label.cells,
            label.x,
            label.y,
            layout.baseline,
            layout.cell_w,
            pack_color(&label.color, 255),
            label.round_y_up,
            last.text_band,
            &mut fg,
        );
        let suffix = label.x + (label.cells.len() - target.len()) as f32 * layout.cell_w;
        assert!(
            fg.batches
                .iter()
                .flat_map(|batch| &batch.vertices)
                .any(|vertex| vertex.pos[0] > suffix)
        );
    }
    queue.submit([]);
    atlas.end_frame();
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

pub(super) fn push_card_paint(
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

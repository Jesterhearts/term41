#[cfg(test)]
use config41::ColorPalette;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::card::CardPaint;
use renderer41::card::CardStyle;
use renderer41::card::card_paint;
use renderer41::layout::FrameLayout;
use renderer41::overlay::Label;
use renderer41::overlay::Overlay;
use renderer41::text::GlyphRaster;
use renderer41::text::place_overlay_glyph;
#[cfg(test)]
use smol_str::SmolStr;

use super::super::geometry::FgGeometry;
use super::super::geometry::push_fg_quad;
use super::super::vertices::BgVertex;
use super::super::vertices::pack_color;
use super::super::vertices::push_rect;
use super::GlyphUploader;
use crate::renderer::glyph_atlas::AtlasMiss;
#[cfg(test)]
use crate::renderer::glyph_atlas::GlyphAtlas;

/// Returns whether every glyph that needed a quad had an atlas slot.
pub(in crate::renderer::r#impl) fn render_overlay(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    overlay: Overlay,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) -> bool {
    push_card_paint(overlay.rects, bg_vertices, bg_indices);
    let mut text_complete = true;
    for label in overlay.labels {
        text_complete &= render_banded_overlay_label(
            uploader,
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
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    label: &Label,
    layout: &FrameLayout,
    fg: &mut FgGeometry,
) {
    render_banded_overlay_label(uploader, font_system, label, layout, None, fg);
}

fn render_banded_overlay_label(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    label: &Label,
    layout: &FrameLayout,
    text_band: Option<(f32, f32)>,
    fg: &mut FgGeometry,
) -> bool {
    let attrs = vec![CellAttrs::default(); label.cells.len()];
    let shaped = font_system.shape_row(&label.cells, &attrs);
    let color = pack_color(&label.color, 255);
    let [red, green, blue, _] = color.to_be_bytes();

    let mut text_complete = true;
    for sg in &shaped {
        let request = font41::GlyphRasterRequest::unscaled(sg, [red, green, blue]);
        let slot = match uploader.atlas.ensure_cached(
            uploader.device,
            uploader.queue,
            font_system,
            request,
        ) {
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

        let Some(placed) = place_overlay_glyph(
            label,
            sg,
            GlyphRaster {
                size: [slot.width(), slot.height()],
                bearing: [slot.bearing_x, slot.bearing_y],
                ink_rows: slot.ink_rows,
                is_color: slot.is_color,
            },
            layout,
            text_band,
            font_system.cell_height() as f32,
        ) else {
            continue;
        };
        let (u, v) = (slot.x() as f32, slot.y() as f32);
        push_fg_quad(
            fg,
            slot.page_index,
            [
                [placed.x.start, placed.y.start],
                [placed.x.end, placed.y.start],
                [placed.x.start, placed.y.end],
                [placed.x.end, placed.y.end],
            ],
            [
                u + placed.sample_x.start,
                v + placed.sample_y.start,
                u + placed.sample_x.end,
                v + placed.sample_y.end,
            ],
            color,
            slot.is_color,
        );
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
    let cell_w = fonts.cell_width() as f32;
    let mut render = |atlas: &mut GlyphAtlas| {
        atlas.begin_frame(0);
        let mut fg = FgGeometry::default();
        let label = Label {
            cells: cells.to_vec(),
            x: 0.0,
            y: 0.0,
            color: palette::Srgb::new(255, 255, 255),
            round_y_up: false,
            text_band: None,
        };
        let layout = FrameLayout::new(&fonts, 0, false, 32);
        assert!(render_banded_overlay_label(
            &mut GlyphUploader {
                device: &device,
                queue: &queue,
                atlas
            },
            &mut fonts,
            &label,
            &layout,
            None,
            &mut fg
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
        render_banded_overlay_label(
            &mut GlyphUploader {
                device: &device,
                queue: &queue,
                atlas: &mut atlas,
            },
            &mut fonts,
            label,
            &layout,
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
        render_banded_overlay_label(
            &mut GlyphUploader {
                device: &device,
                queue: &queue,
                atlas: &mut atlas,
            },
            &mut fonts,
            label,
            &layout,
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

use std::time::Duration;

use font41::FontSystem;
use renderer41::card::CardStyle;
use renderer41::card::card_paint;
use renderer41::paint::TabBarPlan;
use renderer41::paint::TabTooltip;
use renderer41::paint::dragged_tab_rects;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_tooltip_layout;

use super::super::geometry::PaintLayer;
use super::super::vertices::pack_color;
use super::super::vertices::push_rect;
use super::GlyphUploader;
use super::label::shape_and_render_label;
use super::popup::push_card_paint;

pub(in crate::renderer::r#impl) fn render_tab_bar_layer(
    uploader: &mut GlyphUploader<'_>,
    fonts: &mut FontSystem,
    plan: &TabBarPlan,
    surface_w: f32,
    bar_h: f32,
    elapsed: Duration,
    dragged: bool,
    layer: &mut PaintLayer,
) {
    let cell_w = fonts.cell_width() as f32;
    let (rects, tabs) = if dragged {
        (
            dragged_tab_rects(plan, cell_w, bar_h, elapsed),
            plan.dragged_tab.as_slice(),
        )
    } else {
        (
            tab_bar_rects(plan, surface_w, cell_w, bar_h, elapsed),
            plan.tabs.as_slice(),
        )
    };
    for rect in rects {
        push_rect(
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            pack_color(&rect.color, 255),
            &mut layer.bg.vertices,
            &mut layer.bg.indices,
        );
    }
    let color = pack_color(&plan.label_fg, 255);
    for tab in tabs {
        if let Some(indicator) = &tab.indicator {
            shape_and_render_label(
                uploader,
                fonts,
                indicator.label,
                indicator.label_spec,
                pack_color(&indicator.color, 255),
                &mut layer.fg,
            );
        }
        shape_and_render_label(
            uploader,
            fonts,
            &tab.label,
            tab.label_spec,
            color,
            &mut layer.fg,
        );
    }
    if !dragged {
        let button = &plan.new_tab_button;
        shape_and_render_label(
            uploader,
            fonts,
            &button.label,
            button.label_spec,
            color,
            &mut layer.fg,
        );
        for button in &plan.buttons {
            shape_and_render_label(
                uploader,
                fonts,
                button.label,
                button.label_spec,
                color,
                &mut layer.fg,
            );
        }
    }
}

pub(in crate::renderer::r#impl) fn render_tab_tooltip(
    uploader: &mut GlyphUploader<'_>,
    fonts: &mut FontSystem,
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    surface_h: f32,
    style: &CardStyle,
    layer: &mut PaintLayer,
) {
    let panel = tab_tooltip_layout(tooltip, tab_bar_h, surface_h, fonts.cell_height() as f32);
    push_card_paint(card_paint(panel, style), &mut layer.bg);
    let color = pack_color(&style.text, 255);
    for (line, spec) in tooltip.labels(panel.1) {
        shape_and_render_label(uploader, fonts, line, spec, color, &mut layer.fg);
    }
}

#[cfg(test)]
mod tests {
    use config41::ColorPalette;
    use renderer41::TabBarEntry;
    use renderer41::layout::tab_bar_height;
    use renderer41::paint::build_tab_bar_plan;
    use terminal41::ActivityState;
    use terminal41::TabActivity;

    use super::*;
    use crate::renderer::glyph_atlas::GlyphAtlas;

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn gpu_tab_bar_renders_full_character_status_indicators() {
        let (device, queue) = crate::graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::embedded(18.0, 1);
        let palette = ColorPalette::default();
        let cell_w = fonts.cell_width() as f32;
        let bar_h = tab_bar_height(fonts.cell_height()) as f32;
        let surface_w = 60.0 * cell_w;
        atlas.begin_frame(0);

        for (state, expected_color) in [
            (ActivityState::Paused, palette.ansi[11]),
            (ActivityState::Blocked, palette.ansi[11]),
            (ActivityState::Done, palette.ansi[10]),
            (ActivityState::Error, palette.ansi[9]),
        ] {
            let activity = TabActivity {
                state,
                progress: None,
                detail: None,
            };
            let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
                label: "Build",
                active: false,
                activity: Some(&activity),
                drag_left: None,
            })];
            let plan = build_tab_bar_plan(
                &tabs,
                &palette,
                "+".into(),
                None,
                false,
                surface_w,
                &mut fonts,
            );
            let mut layer = PaintLayer::default();
            render_tab_bar_layer(
                &mut GlyphUploader {
                    device: &device,
                    queue: &queue,
                    atlas: &mut atlas,
                },
                &mut fonts,
                &plan,
                surface_w,
                bar_h,
                Duration::ZERO,
                false,
                &mut layer,
            );
            let expected = pack_color(&expected_color, 255);
            let indicator = plan.tabs[0].indicator.as_ref().expect("indicator");
            let slot_left = indicator.label_spec.x;
            let slot_right = slot_left + cell_w;
            let indicator_vertices: Vec<_> = layer
                .fg
                .batches
                .iter()
                .flat_map(|batch| &batch.vertices)
                .filter(|vertex| {
                    vertex.color == expected
                        && vertex.pos[0] >= slot_left
                        && vertex.pos[0] <= slot_right
                })
                .collect();
            assert!(
                !indicator_vertices.is_empty(),
                "{state:?} should emit foreground quad vertices in its indicator slot"
            );
        }

        queue.submit([]);
        atlas.end_frame();
    }
}

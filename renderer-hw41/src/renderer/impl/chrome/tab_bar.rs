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

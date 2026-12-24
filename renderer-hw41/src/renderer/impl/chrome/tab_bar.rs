use std::time::Duration;

use config41::ColorPalette;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::TabBarEntry;
use renderer41::TabBarHover;
use renderer41::TabMenuLayout;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;
use renderer41::paint::PaintedTabBar;
use renderer41::paint::TabTooltip;
use renderer41::paint::build_tab_bar_plan;
use renderer41::paint::dragged_tab_rects;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_title_offset;
use renderer41::paint::tab_tooltip_layout;
use smol_str::SmolStr;

use super::super::geometry::FgGeometry;
use super::super::geometry::PaintLayer;
use super::super::vertices::BgVertex;
use super::super::vertices::pack_color;
use super::super::vertices::push_rect;
use super::GlyphUploader;
use super::popup::push_card;
use super::popup::render_overlay;

pub(in crate::renderer::r#impl) fn render_tab_bar(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    tabs: &[TabBarEntry],
    palette: &ColorPalette,
    new_tab_text: SmolStr,
    controls: (Option<TabBarHover>, bool),
    (surface_w, surface_h): (f32, f32),
    elapsed: Duration,
    bar_h: f32,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
    overlay_bg_vertices: &mut Vec<BgVertex>,
    overlay_bg_indices: &mut Vec<u32>,
    overlay_fg: &mut FgGeometry,
) -> PaintedTabBar {
    if bar_h == 0.0 {
        return PaintedTabBar::default();
    }
    let cell_w = font_system.cell_width() as f32;
    let cell_h = font_system.cell_height() as f32;
    let label_y = ((bar_h - cell_h) * 0.5).round();
    let title_y = label_y + tab_title_offset(cell_h);
    let baseline = font_system.baseline_offset();
    let plan = build_tab_bar_plan(
        tabs,
        palette,
        new_tab_text,
        controls.0,
        controls.1,
        surface_w,
        font_system,
    );

    let label_fg = pack_color(&plan.label_fg, 255);
    let bar_rects = tab_bar_rects(&plan, surface_w, cell_w, bar_h, elapsed);
    let drag_rects = dragged_tab_rects(&plan, cell_w, bar_h, elapsed);
    for (rects, tabs, vertices, indices, labels) in [
        (
            bar_rects,
            plan.tabs.as_slice(),
            &mut *bg_vertices,
            &mut *bg_indices,
            &mut *fg,
        ),
        (
            drag_rects,
            plan.dragged_tab.as_slice(),
            &mut *overlay_bg_vertices,
            &mut *overlay_bg_indices,
            &mut *overlay_fg,
        ),
    ] {
        for rect in rects {
            push_rect(
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                pack_color(&rect.color, 255),
                vertices,
                indices,
            );
        }
        for tab in tabs {
            super::shape_and_render_label(
                uploader,
                font_system,
                &tab.label,
                CellAttrs::empty(),
                tab.label_x,
                title_y,
                baseline,
                cell_w,
                None,
                Some(cell_h),
                label_fg,
                labels,
            );
        }
    }

    super::shape_and_render_label(
        uploader,
        font_system,
        &plan.new_tab_button.label,
        CellAttrs::empty(),
        plan.new_tab_button.x,
        label_y,
        baseline,
        cell_w,
        Some(plan.new_tab_button.width),
        Some(cell_h),
        label_fg,
        fg,
    );

    for button in &plan.buttons {
        super::shape_and_render_label(
            uploader,
            font_system,
            button.label,
            CellAttrs::empty(),
            button.x,
            label_y,
            baseline,
            cell_w,
            Some(button.width),
            Some(cell_h),
            label_fg,
            fg,
        );
    }

    PaintedTabBar {
        spark_animates: plan.spark_animates((surface_w, surface_h), bar_h),
        tooltip: plan.tooltip,
    }
}

pub(in crate::renderer::r#impl) fn render_tab_context_menu(
    uploader: &mut GlyphUploader<'_>,
    fonts: &mut FontSystem,
    (x, hovered): (f32, Option<usize>),
    layout: &FrameLayout,
    surface: (f32, f32),
    style: &CardStyle,
    layer: &mut PaintLayer,
) {
    let menu = TabMenuLayout::new(x, (layout.cell_w, layout.cell_h), layout.tab_bar_h, surface);
    let overlay = menu.to_overlay(hovered, style, fonts);
    render_overlay(
        uploader,
        fonts,
        overlay,
        layout,
        &mut layer.bg.vertices,
        &mut layer.bg.indices,
        &mut layer.fg,
    );
}

pub(in crate::renderer::r#impl) fn render_tab_tooltip(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    surface_h: f32,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let cell_w = font_system.cell_width() as f32;
    let cell_h = font_system.cell_height() as f32;
    let baseline = font_system.baseline_offset();
    let panel = tab_tooltip_layout(tooltip, tab_bar_h, surface_h, cell_h);
    let (_, y, _, _) = panel;
    push_card(panel, style, bg_vertices, bg_indices);
    for (idx, line) in tooltip.lines.iter().enumerate() {
        super::shape_and_render_label(
            uploader,
            font_system,
            line,
            tooltip.line_attrs(idx),
            tooltip.x + cell_w * 0.5,
            y + (idx as f32 + 0.25) * cell_h,
            baseline,
            cell_w,
            None,
            Some(cell_h),
            pack_color(&style.text, 255),
            fg,
        );
    }
}

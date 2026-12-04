use renderer41::TAB_MENU_ITEMS;
use renderer41::TAB_MENU_WIDTH_CELLS;
use renderer41::card::CardStyle;
use renderer41::paint::TabTooltip;
use renderer41::paint::dragged_tab_rects;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_title_offset;
use renderer41::paint::tab_tooltip_y;

use super::super::*;
use super::popup::push_card;
use super::popup::push_card_item;

pub(in crate::renderer::r#impl) fn render_tab_bar(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    tabs: &[TabBarEntry],
    palette: &ColorPalette,
    new_tab_text: SmolStr,
    controls: &WindowControls,
    bar_h: f32,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
    overlay_bg_vertices: &mut Vec<BgVertex>,
    overlay_bg_indices: &mut Vec<u32>,
    overlay_fg: &mut FgGeometry,
) -> Option<TabTooltip> {
    if bar_h == 0.0 {
        return None;
    }
    let cell_w = font_system.cell_width as f32;
    let cell_h = font_system.cell_height as f32;
    let label_y = ((bar_h - cell_h) * 0.5).round();
    let title_y = label_y + tab_title_offset(cell_h);
    let baseline = font_system.baseline_offset();
    let surface_w = renderer.surface_config.width as f32;
    let plan = build_tab_bar_plan(
        tabs,
        palette,
        new_tab_text,
        controls.hovered,
        controls.maximized,
        surface_w,
        cell_w,
    );

    let label_fg = pack_color(&palette.fg, 255);
    let elapsed = renderer.app_started.elapsed();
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
                renderer,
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
        renderer,
        font_system,
        &plan.new_tab_button.label.to_smolstr(),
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
            renderer,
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

    // ---- Tab context menu ----
    if let Some((menu_x, hovered_idx)) = controls.tab_menu {
        let menu_items = TAB_MENU_ITEMS;
        let menu_w = cell_w * TAB_MENU_WIDTH_CELLS;
        let menu_h = menu_items.len() as f32 * cell_h;
        let mx = menu_x.min(surface_w - menu_w).max(0.0);
        let my = bar_h;

        let style = CardStyle::new(palette, cell_h);
        push_card(
            (mx, my, menu_w, menu_h),
            &style,
            overlay_bg_vertices,
            overlay_bg_indices,
        );

        let margin = cell_w * 0.5;

        for (i, item) in menu_items.iter().enumerate() {
            let iy = my + i as f32 * cell_h;

            if hovered_idx == Some(i) {
                push_card_item(
                    (mx, iy, menu_w, cell_h),
                    &style,
                    style.highlight,
                    overlay_bg_vertices,
                    overlay_bg_indices,
                );
            }

            super::shape_and_render_label(
                renderer,
                font_system,
                item.label,
                CellAttrs::empty(),
                mx + margin,
                iy,
                baseline,
                cell_w,
                None,
                Some(cell_h),
                label_fg,
                overlay_fg,
            );
        }
    }

    plan.tooltip.filter(|_| controls.tab_menu.is_none())
}

pub(in crate::renderer::r#impl) fn render_tab_tooltip(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let cell_w = font_system.cell_width as f32;
    let cell_h = font_system.cell_height as f32;
    let baseline = font_system.baseline_offset();
    let height = ((tooltip.lines.len() as f32 + 0.5) * cell_h).round();
    let y = tab_tooltip_y(
        tab_bar_h,
        height,
        renderer.surface_config.height as f32,
        cell_h,
    );
    push_card(
        (tooltip.x, y, tooltip.width, height),
        style,
        bg_vertices,
        bg_indices,
    );
    for (idx, line) in tooltip.lines.iter().enumerate() {
        super::shape_and_render_label(
            renderer,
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

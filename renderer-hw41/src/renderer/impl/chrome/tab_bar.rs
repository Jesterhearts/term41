use renderer41::TAB_MENU_ITEMS;
use renderer41::TAB_MENU_WIDTH_CELLS;
use renderer41::paint::TabTooltip;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_title_offset;

use super::super::*;

pub(in crate::renderer::r#impl) fn render_tab_bar(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    tabs: &[TabInfo],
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

    for rect in tab_bar_rects(
        &plan,
        surface_w,
        cell_w,
        bar_h,
        renderer.app_started.elapsed(),
    ) {
        push_rect(
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            pack_color(&rect.color, 255),
            bg_vertices,
            bg_indices,
        );
    }

    let label_fg = pack_color(&palette.fg, 255);

    for tab in &plan.tabs {
        super::shape_and_render_label(
            renderer,
            font_system,
            &tab.label,
            tab.label_x,
            title_y,
            baseline,
            cell_w,
            None,
            Some(cell_h),
            label_fg,
            fg,
        );
    }

    super::shape_and_render_label(
        renderer,
        font_system,
        &plan.new_tab_button.label.to_smolstr(),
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

        // Panel background.
        let panel_bg = pack_color(&Srgb::new(30, 30, 38), 255);
        push_rect(
            mx,
            my,
            menu_w,
            menu_h,
            panel_bg,
            overlay_bg_vertices,
            overlay_bg_indices,
        );

        // Border lines (top and bottom).
        let border_color = pack_color(&Srgb::new(80, 80, 100), 255);
        push_rect(
            mx,
            my,
            menu_w,
            1.0,
            border_color,
            overlay_bg_vertices,
            overlay_bg_indices,
        );
        push_rect(
            mx,
            my + menu_h - 1.0,
            menu_w,
            1.0,
            border_color,
            overlay_bg_vertices,
            overlay_bg_indices,
        );

        let normal_fg = pack_color(&Srgb::new(220, 220, 220), 255);
        let hover_bg = pack_color(&Srgb::new(55, 55, 70), 255);
        let margin = cell_w * 0.5;

        for (i, item) in menu_items.iter().enumerate() {
            let iy = my + i as f32 * cell_h;

            if hovered_idx == Some(i) {
                push_rect(
                    mx,
                    iy,
                    menu_w,
                    cell_h,
                    hover_bg,
                    overlay_bg_vertices,
                    overlay_bg_indices,
                );
            }

            super::shape_and_render_label(
                renderer,
                font_system,
                item.label,
                mx + margin,
                iy,
                baseline,
                cell_w,
                None,
                Some(cell_h),
                normal_fg,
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
    y: f32,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let cell_w = font_system.cell_width as f32;
    let cell_h = font_system.cell_height as f32;
    let baseline = font_system.baseline_offset();
    let height = (tooltip.lines.len() as f32 + 0.5) * cell_h;
    let panel_bg = pack_color(&Srgb::new(30, 30, 38), 255);
    let border = pack_color(&Srgb::new(80, 80, 100), 255);
    push_rect(
        tooltip.x,
        y,
        tooltip.width,
        height,
        panel_bg,
        bg_vertices,
        bg_indices,
    );
    for border_y in [y, y + height - 1.0] {
        push_rect(
            tooltip.x,
            border_y,
            tooltip.width,
            1.0,
            border,
            bg_vertices,
            bg_indices,
        );
    }
    for (idx, line) in tooltip.lines.iter().enumerate() {
        super::shape_and_render_label(
            renderer,
            font_system,
            line,
            tooltip.x + cell_w * 0.5,
            y + (idx as f32 + 0.25) * cell_h,
            baseline,
            cell_w,
            None,
            Some(cell_h),
            pack_color(&Srgb::new(220, 220, 220), 255),
            fg,
        );
    }
}

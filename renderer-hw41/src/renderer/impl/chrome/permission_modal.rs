use renderer41::PermissionChoice;
use renderer41::card::CardStyle;
use renderer41::permissions::permission_button_layout;
use renderer41::permissions::permission_feature_line;
use renderer41::permissions::permission_panel_rect;

use super::super::*;
use super::popup::push_card;
use super::popup::push_card_item;

pub(in crate::renderer::r#impl) fn render_permission_modal(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    modal: &PermissionModal,
    layout: &FrameLayout,
    style: &CardStyle,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let surface_w = renderer.surface_config.width as f32;
    let surface_h = renderer.surface_config.height as f32;
    let panel = permission_panel_rect(
        &modal.feature,
        layout.cell_w,
        layout.cell_h,
        surface_w,
        surface_h,
        layout.tab_bar_h,
    );
    let buttons = permission_button_layout(
        &modal.feature,
        layout.cell_w,
        layout.cell_h,
        surface_w,
        surface_h,
        layout.tab_bar_h,
    );

    let text_fg = pack_color(&style.text, 255);
    push_card(panel, style, bg_vertices, bg_indices);
    for (button, choice) in [
        (buttons.yes, PermissionChoice::Allow),
        (buttons.no, PermissionChoice::Deny),
    ] {
        let fill = if modal.hovered == Some(choice) {
            style.highlight
        } else {
            style.control
        };
        push_card_item(button, style, fill, bg_vertices, bg_indices);
    }

    let baseline = font_system.baseline_offset();
    let feature_line = permission_feature_line(&modal.feature);
    super::shape_centered_popup_line(
        renderer,
        font_system,
        &feature_line,
        panel,
        panel.1 + layout.cell_h,
        baseline,
        layout.cell_w,
        text_fg,
        fg,
    );
    super::shape_centered_popup_line(
        renderer,
        font_system,
        "Would you like to allow this?",
        panel,
        panel.1 + 2.0 * layout.cell_h,
        baseline,
        layout.cell_w,
        text_fg,
        fg,
    );
    super::shape_popup_line(
        renderer,
        font_system,
        "[y]es",
        buttons.yes.0 + layout.cell_w,
        buttons.yes.1,
        baseline,
        layout.cell_w,
        layout.cell_h,
        text_fg,
        fg,
    );
    super::shape_popup_line(
        renderer,
        font_system,
        "[n]o",
        buttons.no.0 + layout.cell_w,
        buttons.no.1,
        baseline,
        layout.cell_w,
        layout.cell_h,
        text_fg,
        fg,
    );
}

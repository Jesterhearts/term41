use super::Overlay;
use crate::PermissionChoice;
use crate::PermissionModal;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::permissions::permission_button_layout;
use crate::permissions::permission_details_fit;
use crate::permissions::permission_panel_rect;
use crate::permissions::visible_permission_lines;

pub fn permission_modal(
    modal: &PermissionModal,
    layout: &FrameLayout,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    let style = &CardStyle::consent(layout.cell_h);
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

    let text_fg = style.text;
    overlay.card(panel, style);
    let can_allow = permission_details_fit(
        &modal.feature,
        layout.cell_w,
        layout.cell_h,
        surface_w,
        surface_h,
        layout.tab_bar_h,
    );
    for (button, choice) in [
        (buttons.yes, PermissionChoice::Allow),
        (buttons.no, PermissionChoice::Deny),
    ] {
        if choice == PermissionChoice::Allow && !can_allow {
            continue;
        }
        let fill = if modal.hovered == Some(choice) {
            style.highlight
        } else {
            style.control
        };
        overlay.item(button, style, fill);
    }

    let lines = visible_permission_lines(
        &modal.feature,
        layout.cell_w,
        layout.cell_h,
        surface_w,
        surface_h,
        layout.tab_bar_h,
    );
    for (row, line) in lines.iter().enumerate() {
        overlay.label(
            line,
            panel.0 + 2.0 * layout.cell_w,
            panel.1 + (row as f32 + 1.0) * layout.cell_h,
            text_fg,
        );
    }
    if can_allow {
        overlay.label(
            "[y]es",
            buttons.yes.0 + layout.cell_w,
            buttons.yes.1,
            text_fg,
        );
    }
    overlay.label("[n]o", buttons.no.0 + layout.cell_w, buttons.no.1, text_fg);
    overlay
}

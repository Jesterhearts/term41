use super::Overlay;
use crate::PermissionChoice;
use crate::PermissionModal;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::permissions::permission_button_layout;
use crate::permissions::permission_feature_line;
use crate::permissions::permission_panel_rect;

pub fn permission_modal(
    modal: &PermissionModal,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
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
    for (button, choice) in [
        (buttons.yes, PermissionChoice::Allow),
        (buttons.no, PermissionChoice::Deny),
    ] {
        let fill = if modal.hovered == Some(choice) {
            style.highlight
        } else {
            style.control
        };
        overlay.item(button, style, fill);
    }

    let feature_line = permission_feature_line(&modal.feature);
    overlay.centered_label(
        &feature_line,
        panel,
        panel.1 + layout.cell_h,
        layout,
        text_fg,
    );
    overlay.centered_label(
        "Would you like to allow this?",
        panel,
        panel.1 + 2.0 * layout.cell_h,
        layout,
        text_fg,
    );
    overlay.label(
        "[y]es",
        buttons.yes.0 + layout.cell_w,
        buttons.yes.1,
        text_fg,
    );
    overlay.label("[n]o", buttons.no.0 + layout.cell_w, buttons.no.1, text_fg);
    overlay
}

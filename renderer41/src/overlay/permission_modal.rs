use super::Overlay;
use crate::PermissionModal;
use crate::card::CardStyle;
use crate::card::ConsentGeometry;
use crate::layout::FrameLayout;

pub fn permission_modal(
    modal: &PermissionModal,
    layout: &FrameLayout,
    surface: (f32, f32),
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let style = &CardStyle::consent(layout.cell_h);
    let view = modal.layout(ConsentGeometry {
        cell: (layout.cell_w, layout.cell_h),
        surface,
        tab_bar_h: layout.tab_bar_h,
    });
    let panel = view.panel;
    overlay.card(panel, style);
    for button in &view.buttons {
        let fill = if modal.hovered == Some(button.choice) {
            style.highlight
        } else {
            style.control
        };
        overlay.item(button.rect, style, fill);
        overlay.label(
            super::cells(fonts, button.label, usize::MAX),
            button.rect.0 + layout.cell_w,
            button.rect.1,
            style.text,
        );
    }
    for (row, line) in view.lines().iter().enumerate() {
        overlay.label(
            super::cells(fonts, line, usize::MAX),
            panel.0 + 2.0 * layout.cell_w,
            panel.1 + (row as f32 + 1.0) * layout.cell_h,
            style.text,
        );
    }
    if let Some((page, total)) = view.page.filter(|&(_, total)| total > 1) {
        overlay.centered_label(
            super::cells(fonts, &format!("{}/{}", page + 1, total), usize::MAX),
            panel,
            panel.1 + panel.3 - 3.0 * layout.cell_h,
            layout,
            style.muted,
        );
    }
    overlay
}

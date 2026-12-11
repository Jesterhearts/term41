use unicode_segmentation::UnicodeSegmentation;

use super::Overlay;
use crate::HistoryConfirmationModal;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::permissions::permission_lines;
use crate::text::chrome_grapheme_width;

const CONFIRM_HINT: &str = "[Enter] confirm   [Esc] cancel";

fn confirmation_width(
    cell_w: f32,
    surface_w: f32,
) -> usize {
    ((surface_w / cell_w) as usize).min(88).saturating_sub(4)
}

pub fn history_confirmation_fits(
    title: &str,
    message: &str,
    (cell_w, cell_h): (f32, f32),
    (surface_w, surface_h): (f32, f32),
    tab_bar_h: f32,
) -> bool {
    if cell_w <= 0.0 || cell_h <= 0.0 {
        return false;
    }
    let width = confirmation_width(cell_w, surface_w);
    if width < 8 {
        return false;
    }
    let rows = confirmation_lines(title, message, width).len() + 2;
    rows as f32 * cell_h <= surface_h - tab_bar_h
}

fn confirmation_lines(
    title: &str,
    message: &str,
    width: usize,
) -> Vec<String> {
    let mut lines = permission_lines(title, width);
    lines.extend(permission_lines(message, width));
    lines.extend(permission_lines(CONFIRM_HINT, width));
    lines
}

#[test]
fn a_long_target_is_visible_in_full_only_if_the_wrapped_card_fits() {
    let title = "Clear directory history?";
    let message = format!("/work/{}", "project-directory".repeat(8));
    let cell = (8.0, 16.0);
    let width = 180.0;
    assert!(!history_confirmation_fits(
        title,
        &message,
        cell,
        (width, 40.0),
        24.0
    ));
    assert!(history_confirmation_fits(
        title,
        &message,
        cell,
        (width, 320.0),
        24.0
    ));
    let columns = confirmation_width(cell.0, width);
    let lines = confirmation_lines(title, &message, columns);
    let title_rows = permission_lines(title, columns).len();
    let hint_rows = permission_lines(CONFIRM_HINT, columns).len();
    assert_eq!(lines[title_rows..lines.len() - hint_rows].concat(), message);
}

pub fn history_confirmation_modal(
    modal: &HistoryConfirmationModal,
    layout: &FrameLayout,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    let width = confirmation_width(layout.cell_w, surface_w);
    if width < 8 || layout.cell_h <= 0.0 {
        return overlay;
    }
    let lines = if history_confirmation_fits(
        &modal.title,
        &modal.message,
        (layout.cell_w, layout.cell_h),
        (surface_w, surface_h),
        layout.tab_bar_h,
    ) {
        confirmation_lines(&modal.title, &modal.message, width)
    } else {
        permission_lines("Resize to see details. [Esc] cancels.", width)
    };
    let width_cells = lines
        .iter()
        .map(|line| {
            line.graphemes(true)
                .map(chrome_grapheme_width)
                .sum::<usize>()
        })
        .max()
        .unwrap_or_default()
        .max(8)
        + 4;
    let panel_w = width_cells as f32 * layout.cell_w;
    let panel_h = (lines.len() + 2) as f32 * layout.cell_h;
    if panel_h > surface_h - layout.tab_bar_h {
        return overlay;
    }
    let panel_x = ((surface_w - panel_w) * 0.5).max(0.0);
    let panel_y = ((surface_h - panel_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);
    let panel = (panel_x, panel_y, panel_w, panel_h);

    let style = CardStyle::consent(layout.cell_h);
    overlay.card(panel, &style);
    for (row, line) in lines.iter().enumerate() {
        overlay.centered_label(
            line,
            panel,
            panel_y + (row + 1) as f32 * layout.cell_h,
            layout,
            style.text,
        );
    }
    overlay
}

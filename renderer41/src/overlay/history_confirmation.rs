use super::Overlay;
use super::resize_hint;
use crate::HistoryConfirmationModal;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::text::wrap_sanitized_lines;

const CONFIRM_HINT: &str = "[Enter] confirm   [Esc] cancel";
const RESIZE_HINTS: [&str; 4] = [
    "Resize to see details. [Esc] cancels.",
    "Resize or [Esc]",
    "Resize",
    "[Esc]",
];

fn confirmation_width(
    cell_w: f32,
    surface_w: f32,
) -> usize {
    ((surface_w / cell_w) as usize).min(88).saturating_sub(4)
}

pub fn history_confirmation_fits(
    title: &str,
    message: &str,
    cell: (f32, f32),
    surface: (f32, f32),
    tab_bar_h: f32,
) -> bool {
    fitting_confirmation_lines(title, message, cell, surface, tab_bar_h).is_some()
}

fn fitting_confirmation_lines(
    title: &str,
    message: &str,
    (cell_w, cell_h): (f32, f32),
    (surface_w, surface_h): (f32, f32),
    tab_bar_h: f32,
) -> Option<Vec<String>> {
    if cell_w <= 0.0 || cell_h <= 0.0 {
        return None;
    }
    let width = confirmation_width(cell_w, surface_w);
    if width < 8 {
        return None;
    }
    let lines = confirmation_lines(title, message, width);
    let rows = lines.len() + 2;
    (rows as f32 * cell_h <= surface_h - tab_bar_h).then_some(lines)
}

fn confirmation_lines(
    title: &str,
    message: &str,
    width: usize,
) -> Vec<String> {
    let mut lines = wrap_sanitized_lines(title, width);
    lines.extend(wrap_sanitized_lines(message, width));
    lines.extend(wrap_sanitized_lines(CONFIRM_HINT, width));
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
    let title_rows = wrap_sanitized_lines(title, columns).len();
    let hint_rows = wrap_sanitized_lines(CONFIRM_HINT, columns).len();
    assert_eq!(lines[title_rows..lines.len() - hint_rows].concat(), message);
}

pub fn history_confirmation_modal(
    modal: &HistoryConfirmationModal,
    layout: &FrameLayout,
    (surface_w, surface_h): (f32, f32),
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let Some(lines) = fitting_confirmation_lines(
        modal.title(),
        modal.message(),
        (layout.cell_w, layout.cell_h),
        (surface_w, surface_h),
        layout.tab_bar_h,
    ) else {
        return resize_hint(layout, (surface_w, surface_h), 0.0, &RESIZE_HINTS, fonts);
    };
    let width = confirmation_width(layout.cell_w, surface_w);
    let lines: Vec<_> = lines
        .iter()
        .map(|line| super::cells(fonts, line, width))
        .collect();
    let width_cells = lines.iter().map(Vec::len).max().unwrap_or_default().max(8) + 4;
    let panel_w = width_cells as f32 * layout.cell_w;
    let panel_h = (lines.len() + 2) as f32 * layout.cell_h;
    let panel_x = ((surface_w - panel_w) * 0.5).max(0.0);
    let panel_y = ((surface_h - panel_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);
    let panel = (panel_x, panel_y, panel_w, panel_h);

    let mut overlay = Overlay::default();
    let style = CardStyle::consent(layout.cell_h);
    overlay.card(panel, &style);
    for (row, line) in lines.into_iter().enumerate() {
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

#[test]
fn a_compact_close_hint_does_not_unlock_confirmation() {
    use utils41::Instant;

    use crate::Dialog;
    use crate::Overlays;
    use crate::card::ConsentGeometry;

    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 12.0,
        gutter_px: 0.0,
        tab_bar_h: 24.0,
        block_y_offset: 0.0,
        sticky_prompt_at_top: false,
    };
    let modal = HistoryConfirmationModal::new(
        "Close 2 terminal sessions?".into(),
        "Enter closes this window and its sessions. Escape cancels.".into(),
    );
    let overlays = Overlays {
        dialog: Some(Dialog::Confirmation(modal.clone())),
        ..Default::default()
    };
    let mut fonts = font41::FontSystem::embedded(16.0, 1);
    let style = CardStyle::consent(layout.cell_h);
    let overlays = overlays.resolve();
    for surface in [(320.0, 72.0), (128.0, 40.0)] {
        let geometry = ConsentGeometry {
            cell: (layout.cell_w, layout.cell_h),
            surface,
            tab_bar_h: layout.tab_bar_h,
        };
        let overlay = overlays
            .dialog_overlay(&layout, &style, surface, &mut fonts)
            .unwrap();
        let [label] = overlay.labels.as_slice() else {
            panic!("expected one hint row");
        };
        assert!(label.cells.concat().starts_with("Resize"));
        assert!(label.y >= geometry.tab_bar_h);
        assert!(label.y + layout.cell_h <= surface.1);
        overlays.acknowledge_presentation(true, geometry, 0.0, Instant::now());
        assert!(!modal.was_presented_at(geometry));
    }

    let surface = (320.0, 160.0);
    let geometry = ConsentGeometry {
        cell: (layout.cell_w, layout.cell_h),
        surface,
        tab_bar_h: layout.tab_bar_h,
    };
    let overlay = overlays
        .dialog_overlay(&layout, &style, surface, &mut fonts)
        .unwrap();
    assert!(
        overlay
            .labels
            .iter()
            .any(|label| label.cells.concat() == CONFIRM_HINT)
    );
    overlays.acknowledge_presentation(false, geometry, 0.0, Instant::now());
    assert!(!modal.was_presented_at(geometry));
    overlays.acknowledge_presentation(true, geometry, 0.0, Instant::now());
    assert!(modal.was_presented_at(geometry));
}

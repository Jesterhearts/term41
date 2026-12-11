use super::Overlay;
use crate::RecordingPopup;
use crate::card::CardStyle;
use crate::card::ConsentGeometry;
use crate::layout::FrameLayout;
use crate::permissions::permission_lines;
use crate::text::chrome_cells;

fn available_cells(
    geometry: ConsentGeometry,
    gutter: f32,
) -> usize {
    (((geometry.surface.0 - gutter) / geometry.cell.0) as usize).saturating_sub(2)
}

fn wrapped_lines(
    popup: &RecordingPopup,
    width: usize,
) -> impl Iterator<Item = String> + '_ {
    popup
        .lines
        .iter()
        .flat_map(move |line| permission_lines(line, width))
}

pub fn recording_popup_fits(
    popup: &RecordingPopup,
    geometry: ConsentGeometry,
    gutter: f32,
) -> bool {
    let max_cells = available_cells(geometry, gutter);
    geometry.cell.0 > 0.0
        && geometry.cell.1 > 0.0
        && max_cells >= 8
        && !popup.lines.is_empty()
        && (wrapped_lines(popup, max_cells).count() + 1) as f32 * geometry.cell.1
            <= geometry.surface.1 - geometry.tab_bar_h
}

pub fn recording_popup(
    popup: &RecordingPopup,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    if popup.lines.is_empty() {
        return overlay;
    }

    let margin_x = layout.cell_w;
    let margin_y = layout.cell_h * 0.5;
    let geometry = ConsentGeometry {
        cell: (layout.cell_w, layout.cell_h),
        surface: (surface_w, surface_h),
        tab_bar_h: layout.tab_bar_h,
    };
    let max_cells = available_cells(geometry, layout.gutter_px);
    if max_cells == 0 {
        return overlay;
    }
    let lines: Vec<_> = wrapped_lines(popup, max_cells)
        .map(|line| chrome_cells(&line, max_cells))
        .collect();
    let width_cells = lines.iter().map(Vec::len).max().unwrap_or(1);
    let popup_w = (width_cells as f32 + 2.0) * layout.cell_w;
    let popup_h = lines.len() as f32 * layout.cell_h + margin_y * 2.0;
    let popup_x = ((surface_w - popup_w) * 0.5).max(layout.gutter_px);
    let popup_y = ((surface_h - popup_h + layout.tab_bar_h) * 0.5).max(layout.tab_bar_h);

    let text_fg = style.text;
    overlay.card((popup_x, popup_y, popup_w, popup_h), style);

    for (i, cells) in lines.into_iter().enumerate() {
        overlay.labels.push(super::Label {
            cells,
            x: popup_x + margin_x,
            y: popup_y + margin_y + i as f32 * layout.cell_h,
            color: text_fg,
            round_y_up: false,
        });
    }
    overlay
}

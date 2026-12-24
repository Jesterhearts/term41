use super::Overlay;
use crate::RecordingPopup;
use crate::card::CardStyle;
use crate::card::ConsentGeometry;
use crate::layout::FrameLayout;
use crate::permissions::permission_lines;

fn text_area(
    geometry: ConsentGeometry,
    gutter: f32,
) -> Option<(usize, usize)> {
    let (cell_w, cell_h) = geometry.cell;
    if cell_w <= 0.0 || cell_h <= 0.0 {
        return None;
    }
    let columns = (((geometry.surface.0 - gutter) / cell_w) as usize).saturating_sub(2);
    let rows = (((geometry.surface.1 - geometry.tab_bar_h) / cell_h) as usize).saturating_sub(1);
    (columns >= 8 && rows > 0).then_some((columns, rows))
}

fn required_lines(
    popup: &RecordingPopup,
    width: usize,
) -> impl Iterator<Item = String> + '_ {
    popup
        .lines()
        .iter()
        .flat_map(move |line| permission_lines(line, width))
}

pub fn recording_popup_fits(
    popup: &RecordingPopup,
    geometry: ConsentGeometry,
    gutter: f32,
) -> bool {
    text_area(geometry, gutter).is_some_and(|(columns, rows)| {
        let required_rows = required_lines(popup, columns)
            .take(rows.saturating_add(1))
            .count();
        required_rows > 0 && required_rows <= rows
    })
}

fn resize_hint(
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let available_h = surface_h - layout.tab_bar_h;
    if layout.cell_w <= 0.0 || layout.cell_h <= 0.0 || available_h < layout.cell_h {
        return overlay;
    }
    let available_w = surface_w - layout.gutter_px;
    let columns = (available_w / layout.cell_w) as usize;
    let Some(text) = ["Resize to see recording prompt", "Resize"]
        .into_iter()
        .find(|hint| hint.len() <= columns)
    else {
        return overlay;
    };
    let line = super::cells(fonts, text, columns);
    let width = (line.len() + 2).min(columns) as f32 * layout.cell_w;
    let x = layout.gutter_px + (available_w - width) * 0.5;
    let y = layout.tab_bar_h + (available_h - layout.cell_h) * 0.5;
    let panel = (x, y, width, layout.cell_h);
    overlay.card(panel, style);
    overlay.centered_label(line, panel, y, layout, style.text);
    overlay.text_band = Some((y, y + layout.cell_h));
    overlay
}

pub fn recording_popup(
    popup: &RecordingPopup,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let margin_x = layout.cell_w;
    let margin_y = layout.cell_h * 0.5;
    let geometry = ConsentGeometry {
        cell: (layout.cell_w, layout.cell_h),
        surface: (surface_w, surface_h),
        tab_bar_h: layout.tab_bar_h,
    };
    let Some((columns, rows)) = text_area(geometry, layout.gutter_px) else {
        return resize_hint(layout, style, (surface_w, surface_h), fonts);
    };
    let mut lines: Vec<_> = required_lines(popup, columns)
        .take(rows.saturating_add(1))
        .map(|line| super::cells(fonts, &line, columns))
        .collect();
    if lines.is_empty() {
        return overlay;
    }
    if lines.len() > rows {
        return resize_hint(layout, style, (surface_w, surface_h), fonts);
    }
    if let Some(detail) = popup.detail()
        && let detail_rows = rows - lines.len()
        && detail_rows > 0
    {
        let detail = permission_lines(detail, columns);
        lines.extend(
            detail
                .iter()
                .take(detail_rows)
                .enumerate()
                .map(|(i, line)| {
                    if i + 1 == detail_rows && detail.len() > detail_rows {
                        let suffix = super::cells(fonts, "\u{2026}", columns);
                        let mut cells = super::cells(fonts, line, columns - suffix.len());
                        cells.extend(suffix);
                        cells
                    } else {
                        super::cells(fonts, line, columns)
                    }
                }),
        );
    }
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

#[cfg(test)]
mod tests {
    use utils41::Instant;

    use super::*;

    #[test]
    fn compact_recording_hint_does_not_unlock_confirmation() {
        let popup = RecordingPopup::new(vec![
            "Finishing recordings".into(),
            "Unsaved recordings may be lost".into(),
            "Enter: close now".into(),
        ]);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let style = CardStyle::consent(layout.cell_h);
        let mut fonts = crate::overlay::test_fonts();
        let overlays = crate::Overlays {
            dialog: Some(crate::Dialog::Recording(popup.clone())),
            ..Default::default()
        };
        let overlays = overlays.resolve();
        for (surface, hint) in [
            ((284.0, 40.0), "Resize to see recording prompt"),
            ((92.0, 56.0), "Resize"),
            ((60.0, 40.0), "Resize"),
            ((60.0, 160.0), "Resize"),
        ] {
            let geometry = ConsentGeometry {
                cell: (layout.cell_w, layout.cell_h),
                surface,
                tab_bar_h: layout.tab_bar_h,
            };
            let overlay = overlays
                .dialog_overlay(&layout, &style, surface, &mut fonts)
                .unwrap();
            let [label] = overlay.labels.as_slice() else {
                panic!("expected a one-line recording hint");
            };
            assert_eq!(label.cells.concat(), hint);
            assert!(label.x >= layout.gutter_px);
            assert!(label.x + label.cells.len() as f32 * layout.cell_w <= surface.0);
            assert!(label.y >= layout.tab_bar_h);
            assert!(label.y + layout.cell_h <= surface.1);
            overlays.acknowledge_presentation(true, geometry, layout.gutter_px, Instant::now());
            assert!(!popup.was_presented_at(geometry, layout.gutter_px));
        }
    }

    #[test]
    fn required_prompt_precedes_elided_details() {
        let popup = RecordingPopup::new(vec![
            "Finishing recordings".into(),
            "Unsaved recordings may be lost".into(),
            "Enter: close now".into(),
        ])
        .with_detail("界e\u{301}".repeat(40));
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let style = CardStyle::consent(layout.cell_h);
        let labels = |height| {
            recording_popup(
                &popup,
                &layout,
                &style,
                (284.0, height),
                &mut crate::overlay::test_fonts(),
            )
            .labels
            .iter()
            .map(|label| {
                assert!(label.x >= layout.gutter_px);
                assert!(label.x + label.cells.len() as f32 * layout.cell_w <= 284.0);
                assert!(label.y >= layout.tab_bar_h);
                assert!(label.y + layout.cell_h <= height);
                label.cells.concat()
            })
            .collect::<Vec<_>>()
        };
        let compact = labels(88.0);
        assert_eq!(
            compact,
            [
                "Finishing recordings",
                "Unsaved recordings may be lost",
                "Enter: close now",
            ]
        );
        let with_detail = labels(104.0);
        assert_eq!(&with_detail[..3], compact);
        assert_eq!(with_detail[3], format!("{}…", "界e\u{301}".repeat(10)));
        assert_eq!(labels(168.0)[3..].concat(), "界e\u{301}".repeat(40));

        let mut geometry = ConsentGeometry {
            cell: (layout.cell_w, layout.cell_h),
            surface: (284.0, 88.0),
            tab_bar_h: layout.tab_bar_h,
        };
        assert!(!popup.was_presented_at(geometry, layout.gutter_px));
        popup.acknowledge_if_readable(geometry, layout.gutter_px, Instant::now());
        assert!(popup.was_presented_at(geometry, layout.gutter_px));
        geometry.surface.0 -= 24.0;
        assert!(!popup.was_presented_at(geometry, layout.gutter_px));
        popup.acknowledge_if_readable(geometry, layout.gutter_px, Instant::now());
        assert!(!popup.was_presented_at(geometry, layout.gutter_px));
        assert!(labels(72.0).iter().all(|line| !line.contains("Enter")));
    }
}

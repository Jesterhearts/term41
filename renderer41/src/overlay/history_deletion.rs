use super::Overlay;
use super::QueryLine;
use crate::HistoryDeletionView;
use crate::PreeditField;
use crate::PreeditState;
use crate::card::CardStyle;
use crate::card::ConsentGeometry;
use crate::layout::FrameLayout;
use crate::layout::truncate_command_label;

const HEADER_ROWS: usize = 5;

struct HistoryPanel {
    width: usize,
    top: f32,
    header_rows: usize,
    result_rows: usize,
}

fn history_panel(geometry: ConsentGeometry) -> HistoryPanel {
    let (cell_w, cell_h) = geometry.cell;
    let (surface_w, surface_h) = geometry.surface;
    let width = if cell_w > 0.0 {
        ((surface_w / cell_w) as usize).min(96)
    } else {
        0
    };
    let rows = if cell_h > 0.0 {
        ((surface_h - geometry.tab_bar_h) / cell_h) as usize
    } else {
        0
    };
    let header_rows = if rows > HEADER_ROWS {
        HEADER_ROWS
    } else {
        rows.min(3)
    };
    let margin = rows.saturating_sub(HEADER_ROWS + 1).min(3);
    let result_rows = if width >= 10 {
        rows.saturating_sub(header_rows + margin)
    } else {
        0
    };
    HistoryPanel {
        width,
        top: geometry.tab_bar_h + margin as f32 * cell_h,
        header_rows,
        result_rows,
    }
}

pub fn history_deletion_visible_rows(geometry: ConsentGeometry) -> usize {
    history_panel(geometry).result_rows
}

pub fn history_deletion(
    history_view: &HistoryDeletionView,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
    preedit: Option<&PreeditState>,
) -> Overlay {
    let mut overlay = Overlay::default();
    let panel = history_panel(ConsentGeometry {
        cell: (layout.cell_w, layout.cell_h),
        surface: (surface_w, surface_h),
        tab_bar_h: layout.tab_bar_h,
    });
    if panel.width == 0 || panel.header_rows == 0 {
        return overlay;
    }
    let text_cells = panel.width.saturating_sub(4);
    let panel_w = panel.width as f32 * layout.cell_w;
    let panel_x = ((surface_w - panel_w) * 0.5).floor();
    let panel_y = panel.top;
    let visible_rows = history_view.rows.len().min(panel.result_rows);
    let first_row = history_view
        .scroll
        .min(history_view.rows.len().saturating_sub(visible_rows));
    let panel_h = (visible_rows + panel.header_rows) as f32 * layout.cell_h;

    let border = style.border;
    let text_fg = style.text;
    let hint_fg = style.muted;

    overlay.card((panel_x, panel_y, panel_w, panel_h), style);
    let label_x = panel_x + layout.cell_w;
    let resize = panel.result_rows == 0;
    let title = if resize {
        "Resize to review history"
    } else {
        "Filter history entries"
    };
    let label = |overlay: &mut Overlay, text: &str, row: usize| {
        overlay.label(
            &truncate_command_label(text, panel.width.saturating_sub(2)),
            label_x,
            panel_y + row as f32 * layout.cell_h,
            hint_fg,
        );
    };
    label(&mut overlay, title, 0);
    if panel.header_rows >= 2 && text_cells > 0 {
        overlay.item(
            (panel_x, panel_y + layout.cell_h, panel_w, layout.cell_h),
            style,
            style.control,
        );
        QueryLine {
            x: label_x,
            y: panel_y + layout.cell_h,
            right: panel_x + panel_w,
            cols: text_cells,
        }
        .paint(
            &mut overlay,
            &history_view.query,
            preedit.filter(|state| state.field == PreeditField::HistoryFilter),
            layout,
            text_fg,
        );
    }
    let count = history_view.rows.len();
    if panel.header_rows == HEADER_ROWS {
        let instructions = if resize {
            "Resize to review results. Escape cancels."
        } else if history_view.ready {
            "Type to filter. Enter reviews deletion. Escape cancels."
        } else {
            "History changed. Escape cancels."
        };
        label(&mut overlay, instructions, 2);
        label(&mut overlay, &format!("{count} matches"), 3);
        overlay.rect(
            (
                panel_x + 1.0,
                panel_y + 4.0 * layout.cell_h,
                (panel_w - 2.0).max(0.0),
                1.0,
            ),
            border,
        );
    } else if panel.header_rows >= 3 {
        let instructions = if resize {
            "Resize to see results. Esc cancels.".to_owned()
        } else if history_view.ready {
            format!("{count} matches. Enter reviews. Esc cancels.")
        } else {
            "History changed. Esc cancels.".to_owned()
        };
        label(&mut overlay, &instructions, 2);
    }

    for (visible_idx, entry) in history_view
        .rows
        .iter()
        .skip(first_row)
        .take(visible_rows)
        .enumerate()
    {
        let row_y = panel_y + (visible_idx + panel.header_rows) as f32 * layout.cell_h;
        overlay.item(
            (panel_x, row_y, panel_w, layout.cell_h),
            style,
            style.control,
        );
        let command_cells = text_cells.saturating_mul(2) / 3;
        let cwd_cells = text_cells.saturating_sub(command_cells + 1);
        let command = truncate_command_label(&entry.command, command_cells);
        let cwd = truncate_command_label(&entry.cwd, cwd_cells);
        overlay.label(&command, panel_x + layout.cell_w, row_y, text_fg);
        overlay.label(
            &cwd,
            panel_x + (command_cells + 2) as f32 * layout.cell_w,
            row_y,
            hint_fg,
        );
    }

    render_history_deletion_scrollbar(
        history_view,
        first_row,
        visible_rows,
        panel_x + panel_w - layout.cell_w,
        panel_y + panel.header_rows as f32 * layout.cell_h,
        layout.cell_w,
        layout.cell_h,
        style,
        &mut overlay,
    );
    overlay
}

fn render_history_deletion_scrollbar(
    history_view: &HistoryDeletionView,
    first_row: usize,
    visible_rows: usize,
    x: f32,
    y: f32,
    cell_w: f32,
    cell_h: f32,
    style: &CardStyle,
    overlay: &mut Overlay,
) {
    let visible = visible_rows;
    let total = history_view.rows.len();
    if visible == 0 || total <= visible {
        return;
    }
    let track_h = visible as f32 * cell_h;
    let track_w = (cell_w * 0.18).max(2.0);
    let track_x = x + (cell_w - track_w) * 0.5;
    overlay.rect((track_x, y, track_w, track_h), style.border);

    let thumb_h = (track_h * visible as f32 / total as f32).max(cell_h * 0.45);
    let max_start = total.saturating_sub(visible).max(1);
    let scroll_ratio = first_row as f32 / max_start as f32;
    let thumb_y = y + (track_h - thumb_h).max(0.0) * scroll_ratio;
    overlay.rect((track_x, thumb_y, track_w, thumb_h), style.muted);
}

#[test]
fn compact_history_review_paints_whole_result_rows_and_can_scroll() {
    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 12.0,
        gutter_px: 0.0,
        tab_bar_h: 24.0,
        block_y_offset: 0.0,
    };
    let style = CardStyle::consent(layout.cell_h);
    let mut view = HistoryDeletionView::new(
        "cargo".into(),
        ["cargo test", "cargo build"]
            .map(|command| crate::HistoryDeletionRow {
                command: command.into(),
                cwd: "/tmp".into(),
            })
            .into(),
    );
    let mut result_labels = |size, scroll| {
        view.scroll = scroll;
        let geometry = ConsentGeometry {
            cell: (8.0, 16.0),
            surface: size,
            tab_bar_h: 24.0,
        };
        view.acknowledge_if_reviewable(geometry, std::time::Instant::now());
        let overlay = history_deletion(&view, &layout, &style, size, None);
        let labels: Vec<_> = overlay
            .labels
            .iter()
            .filter(|label| label.y >= 72.0)
            .map(|label| {
                assert!(label.y + layout.cell_h <= size.1);
                label.cells.concat()
            })
            .collect();
        assert_eq!(view.was_presented_at(geometry), !labels.is_empty());
        labels
    };
    assert_eq!(result_labels((640.0, 88.0), 0), ["cargo test", "/tmp"]);
    assert_eq!(result_labels((640.0, 88.0), 1), ["cargo build", "/tmp"]);
    assert!(result_labels((640.0, 87.0), 0).is_empty());
    assert!(result_labels((79.0, 88.0), 0).is_empty());
}

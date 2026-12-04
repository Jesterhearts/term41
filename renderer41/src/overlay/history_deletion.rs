use unicode_segmentation::UnicodeSegmentation;

use super::Overlay;
use crate::HistoryDeletionView;
use crate::card::CardStyle;
use crate::layout::FrameLayout;

pub fn history_deletion(
    history_view: &HistoryDeletionView,
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Overlay {
    let mut overlay = Overlay::default();
    let surface_cols = (surface_w / layout.cell_w).floor().max(1.0) as usize;
    let width_cells = 96.min(surface_cols).max(1);
    let text_cells = width_cells.saturating_sub(4);
    let panel_w = width_cells as f32 * layout.cell_w;
    let panel_x = ((surface_w - panel_w) * 0.5).floor().max(0.0);
    let panel_y = layout.tab_bar_h + 3.0 * layout.cell_h;
    if panel_y >= surface_h {
        return overlay;
    }

    let available_rows = ((surface_h - panel_y) / layout.cell_h).floor().max(1.0) as usize;
    let visible_rows = history_view
        .rows
        .len()
        .min(available_rows.saturating_sub(6).max(1));
    let first_row = history_view
        .scroll
        .min(history_view.rows.len().saturating_sub(visible_rows));
    let panel_h = (visible_rows + 6) as f32 * layout.cell_h;

    let border = style.border;
    let text_fg = style.text;
    let hint_fg = style.muted;

    overlay.card((panel_x, panel_y, panel_w, panel_h), style);
    overlay.item(
        (panel_x, panel_y + layout.cell_h, panel_w, layout.cell_h),
        style,
        style.control,
    );
    overlay.rect(
        (
            panel_x + 1.0,
            panel_y + 4.0 * layout.cell_h,
            (panel_w - 2.0).max(0.0),
            1.0,
        ),
        border,
    );

    overlay.label(
        "Filter history entries",
        panel_x + layout.cell_w,
        panel_y,
        hint_fg,
    );
    let query: String = history_view
        .query
        .graphemes(true)
        .take(text_cells)
        .collect();
    overlay.label(
        &query,
        panel_x + layout.cell_w,
        panel_y + layout.cell_h,
        text_fg,
    );
    let query_cells = history_view.query.graphemes(true).count().min(text_cells);
    overlay.rect(
        (
            panel_x + layout.cell_w + query_cells as f32 * layout.cell_w,
            panel_y + layout.cell_h + 2.0,
            1.0,
            (layout.cell_h - 4.0).max(1.0),
        ),
        text_fg,
    );
    let instructions: String = "Type to filter. Enter deletes displayed entries. Empty input or \
                                Escape cancels."
        .graphemes(true)
        .take(text_cells)
        .collect();
    overlay.label(
        &instructions,
        panel_x + layout.cell_w,
        panel_y + 2.0 * layout.cell_h,
        hint_fg,
    );
    overlay.label(
        &format!("{} displayed", history_view.rows.len()),
        panel_x + layout.cell_w,
        panel_y + 3.0 * layout.cell_h,
        hint_fg,
    );

    for (visible_idx, entry) in history_view
        .rows
        .iter()
        .skip(first_row)
        .take(visible_rows)
        .enumerate()
    {
        let Some(entry) = entry else {
            continue;
        };
        let row_y = panel_y + (visible_idx + 5) as f32 * layout.cell_h;
        overlay.item(
            (panel_x, row_y, panel_w, layout.cell_h),
            style,
            style.control,
        );
        let command_cells = text_cells.saturating_mul(2) / 3;
        let cwd_cells = text_cells.saturating_sub(command_cells + 1);
        let command: String = entry.command.graphemes(true).take(command_cells).collect();
        let cwd: String = entry.cwd.graphemes(true).take(cwd_cells).collect();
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
        panel_y + 5.0 * layout.cell_h,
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
    let visible = visible_rows.max(1);
    let total = history_view.rows.len();
    if total <= visible {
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

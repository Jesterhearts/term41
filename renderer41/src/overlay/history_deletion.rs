use super::Overlay;
use crate::HistoryDeletionView;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::layout::truncate_command_label;

pub fn history_deletion_visible_rows(
    surface_h: f32,
    tab_bar_h: f32,
    cell_h: f32,
) -> usize {
    let panel_y = tab_bar_h + 3.0 * cell_h;
    if panel_y >= surface_h {
        return 0;
    }
    let available_rows = ((surface_h - panel_y) / cell_h).floor() as usize;
    available_rows.saturating_sub(6).max(1)
}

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
    let row_capacity = history_deletion_visible_rows(surface_h, layout.tab_bar_h, layout.cell_h);
    if row_capacity == 0 {
        return overlay;
    }

    let visible_rows = history_view.rows.len().min(row_capacity);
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
    let query = truncate_command_label(&history_view.query, text_cells);
    overlay.label(
        &query,
        panel_x + layout.cell_w,
        panel_y + layout.cell_h,
        text_fg,
    );
    let query_cells = crate::text::chrome_cells(&query, text_cells).len();
    overlay.rect(
        (
            panel_x + layout.cell_w + query_cells as f32 * layout.cell_w,
            panel_y + layout.cell_h + 2.0,
            1.0,
            (layout.cell_h - 4.0).max(1.0),
        ),
        text_fg,
    );
    let instructions = truncate_command_label(
        "Type to filter. Enter reviews deletion. Escape cancels.",
        text_cells,
    );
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

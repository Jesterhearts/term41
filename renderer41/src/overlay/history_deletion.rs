use super::Overlay;
use crate::HistoryDeletionView;
use crate::card::CardStyle;
use crate::layout::FrameLayout;
use crate::layout::truncate_command_label;

const HEADER_ROWS: usize = 5;

#[cfg(test)]
#[test]
fn short_history_panel_keeps_only_whole_result_rows() {
    assert_eq!(history_deletion_visible_rows(119.0, 24.0, 16.0), 0);
    assert_eq!(history_deletion_visible_rows(120.0, 24.0, 16.0), 1);
    assert_eq!(history_deletion_visible_rows(152.0, 24.0, 16.0), 1);
}

fn panel_top(
    surface_h: f32,
    tab_bar_h: f32,
    cell_h: f32,
) -> f32 {
    // Give up the top margin before taking space from the first result.
    let margin = ((surface_h - tab_bar_h) / cell_h).floor() - (HEADER_ROWS + 1) as f32;
    tab_bar_h + margin.clamp(0.0, 3.0) * cell_h
}

pub fn history_deletion_visible_rows(
    surface_h: f32,
    tab_bar_h: f32,
    cell_h: f32,
) -> usize {
    let panel_y = panel_top(surface_h, tab_bar_h, cell_h);
    let available_rows = ((surface_h - panel_y) / cell_h).floor() as usize;
    available_rows.saturating_sub(HEADER_ROWS)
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
    let panel_y = panel_top(surface_h, layout.tab_bar_h, layout.cell_h);
    let row_capacity = history_deletion_visible_rows(surface_h, layout.tab_bar_h, layout.cell_h);
    if panel_y + HEADER_ROWS as f32 * layout.cell_h > surface_h {
        return overlay;
    }

    let visible_rows = history_view.rows.len().min(row_capacity);
    let first_row = history_view
        .scroll
        .min(history_view.rows.len().saturating_sub(visible_rows));
    let panel_h = (visible_rows + HEADER_ROWS) as f32 * layout.cell_h;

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
    let instructions = if history_view.ready {
        "Type to filter. Enter reviews deletion. Escape cancels."
    } else {
        "History changed. Escape cancels."
    };
    let instructions = truncate_command_label(instructions, text_cells);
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

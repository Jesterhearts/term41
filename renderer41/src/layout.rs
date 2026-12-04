use std::cmp::Ordering;

use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use unicode_segmentation::UnicodeSegmentation;

/// Keep the number of whole font cells and share leftover pixels between them.
pub fn fitted_cell_pitch(
    available: u32,
    nominal: u32,
) -> f32 {
    let count = available / nominal.max(1);
    if count == 0 {
        nominal.max(1) as f32
    } else {
        available as f32 / count as f32
    }
}

pub fn compute_gutter_width(cell_width: u32) -> u32 {
    (cell_width / 3).max(12)
}

pub fn tab_bar_height(cell_height: u32) -> u32 {
    cell_height.saturating_add(cell_height.div_ceil(2))
}

pub struct FrameLayout {
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
    pub gutter_px: f32,
    pub tab_bar_h: f32,
    pub terminal_y_offset: f32,
    pub block_y_offset: f32,
}

#[derive(Clone, Copy)]
pub struct ClipRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

pub fn image_render_order(
    left: &VisibleImage,
    right: &VisibleImage,
    layout: &FrameLayout,
) -> Ordering {
    let page_x =
        |image: &VisibleImage| image.screen_col as f32 * layout.cell_w + image.cell_x_offset as f32;
    let page_y = |image: &VisibleImage| {
        image.screen_row as f32 * layout.cell_h
            + layout.terminal_y_offset
            + layout.block_y_offset
            + image.cell_y_offset as f32
    };
    left.z_index
        .cmp(&right.z_index)
        .then_with(|| page_y(left).total_cmp(&page_y(right)))
        .then_with(|| page_x(left).total_cmp(&page_x(right)))
        .then_with(|| {
            left.kitty_image_id
                .unwrap_or(u32::MAX)
                .cmp(&right.kitty_image_id.unwrap_or(u32::MAX))
        })
        .then_with(|| left.id.cmp(&right.id))
}

impl ClipRect {
    pub fn for_image(
        self,
        image: &terminal41::VisibleImage,
        layout: &FrameLayout,
    ) -> Self {
        let Some((row, col)) = image.clip_cell else {
            return self;
        };
        let left = layout.gutter_px + col as f32 * layout.cell_w;
        let right = layout.gutter_px + (col + 1) as f32 * layout.cell_w;
        let top = terminal_row_y(row, layout);
        let bottom = terminal_row_y(row + 1, layout);
        Self {
            left: self.left.max(left),
            top: self.top.max(top),
            right: self.right.min(right),
            bottom: self.bottom.min(bottom),
        }
    }
}

impl FrameLayout {
    pub fn new(
        fonts: &font41::FontSystem,
        gutter: u32,
        tab_bar_visible: bool,
        window_height: u32,
    ) -> Self {
        let tab_bar = if tab_bar_visible {
            tab_bar_height(fonts.cell_height)
        } else {
            0
        };
        Self {
            cell_w: fonts.cell_width as f32,
            cell_h: fitted_cell_pitch(window_height.saturating_sub(tab_bar), fonts.cell_height),
            baseline: fonts.baseline_offset(),
            gutter_px: gutter as f32,
            tab_bar_h: tab_bar as f32,
            terminal_y_offset: 0.0,
            block_y_offset: 0.0,
        }
    }
}

/// Pixel position and size of a cursor cell for anchoring the IME popup.
pub fn ime_cursor_rect(
    fonts: &font41::FontSystem,
    gutter: u32,
    tab_bar_visible: bool,
    window_height: u32,
    cursor: (u32, u32),
) -> (f32, f32, f32, f32) {
    let layout = FrameLayout::new(fonts, gutter, tab_bar_visible, window_height);
    let (row, col) = cursor;
    (
        col as f32 * layout.cell_w + layout.gutter_px,
        row as f32 * layout.cell_h + layout.tab_bar_h,
        layout.cell_w,
        layout.cell_h,
    )
}

#[derive(Clone, Copy)]
pub struct CommandCompletionLayout {
    pub x: f32,
    pub y: f32,
    pub cursor_row: u32,
    pub cols: usize,
}

pub fn terminal_row_y(
    row: u32,
    layout: &FrameLayout,
) -> f32 {
    row as f32 * layout.cell_h + layout.tab_bar_h + layout.terminal_y_offset + layout.block_y_offset
}

pub fn snapshot_row_y(
    row: u32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> f32 {
    let terminal_offset =
        if snap.status_line_row == Some(row) || sticky_prompt_row_at_top(row, snap) {
            0.0
        } else {
            layout.terminal_y_offset + layout.block_y_offset
        };
    row as f32 * layout.cell_h + layout.tab_bar_h + terminal_offset
}

fn sticky_prompt_row_at_top(
    row: u32,
    snap: &TermSnapshot,
) -> bool {
    row == 0
        && snap
            .rows
            .iter()
            .any(|snap_row| snap_row.screen_row == 0 && snap_row.sticky_prompt)
}

pub fn row_hidden_by_sticky_prompt(
    snap_row: &RowSnapshot,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> bool {
    if snap_row.sticky_prompt || snap.status_line_row == Some(snap_row.screen_row) {
        return false;
    }
    if !sticky_prompt_row_at_top(0, snap) {
        return false;
    }

    let sticky_top = layout.tab_bar_h;
    let sticky_bottom = sticky_top + layout.cell_h;
    let row_top = snapshot_row_y(snap_row.screen_row, snap, layout);
    let row_bottom = row_top + layout.cell_h;

    row_top < sticky_bottom && row_bottom > sticky_top
}

pub fn terminal_block_y_offset_rows(
    rows: &[RowSnapshot],
    snap: &TermSnapshot,
) -> u32 {
    if snap.on_alt_screen || snap.viewport_offset != 0 {
        return 0;
    }
    let terminal_row_count = rows
        .iter()
        .filter(|row| snap.status_line_row != Some(row.screen_row))
        .filter(|row| row.screen_row < snap.viewport_rows)
        .count();
    if terminal_row_count >= snap.viewport_rows as usize {
        return 0;
    }
    let row_content = rows
        .iter()
        .filter(|row| snap.status_line_row != Some(row.screen_row))
        .filter(|row| row.screen_row < snap.viewport_rows)
        .filter(|row| row_has_rendered_content(row))
        .map(|row| row.screen_row + 1)
        .max()
        .unwrap_or(0);
    let cursor_content = snap.cursor.map_or(
        0,
        |(row, _)| {
            if row < snap.viewport_rows { row + 1 } else { 0 }
        },
    );
    let content_rows = row_content.max(cursor_content);
    if content_rows == 0 {
        return 0;
    }
    snap.viewport_rows.saturating_sub(content_rows)
}

fn row_has_rendered_content(row: &RowSnapshot) -> bool {
    row.block_separator
        || row.cells.iter().any(|cell| cell != " ")
        || row.has_link.iter().any(|&v| v)
}

pub fn visible_command_editor<'a>(
    command_editor: Option<&'a commands41::CommandLineView>,
    snap: &TermSnapshot,
) -> Option<&'a commands41::CommandLineView> {
    command_editor.filter(|_| {
        !snap.command_editor_hidden
            && !snap.on_alt_screen
            && !snap.search_active
            && snap.viewport_offset == 0
    })
}

pub fn apply_terminal_layout_offsets(
    layout: &mut FrameLayout,
    snap: &TermSnapshot,
) -> u32 {
    let block_y_offset_rows = terminal_block_y_offset_rows(&snap.rows, snap);
    layout.block_y_offset = block_y_offset_rows as f32 * layout.cell_h;
    layout.terminal_y_offset = 0.0;
    block_y_offset_rows
}

pub fn command_completion_layout(
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> Option<CommandCompletionLayout> {
    let (cursor_row, cursor_col) = snap.cursor?;
    let block_offset_rows = (layout.block_y_offset / layout.cell_h).round().max(0.0) as u32;
    Some(CommandCompletionLayout {
        x: layout.gutter_px + cursor_col as f32 * layout.cell_w,
        y: terminal_row_y(cursor_row, layout),
        cursor_row: cursor_row.saturating_add(block_offset_rows),
        cols: snap.viewport_cols.saturating_sub(cursor_col) as usize,
    })
}

pub fn command_completion_list_y(
    completion: &CommandCompletionLayout,
    list_h: f32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> f32 {
    match command_editor_popup_side_for_row(completion.cursor_row, snap.viewport_rows) {
        CommandEditorPopupSide::Below => (completion.y + layout.cell_h)
            .min(layout.tab_bar_h + snap.viewport_rows as f32 * layout.cell_h - list_h)
            .max(layout.tab_bar_h),
        CommandEditorPopupSide::Above => (completion.y - list_h).max(layout.tab_bar_h),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandEditorPopupSide {
    Above,
    Below,
}

fn command_editor_popup_side_for_row(
    screen_row: u32,
    viewport_rows: u32,
) -> CommandEditorPopupSide {
    if screen_row < viewport_rows.max(1) / 2 {
        CommandEditorPopupSide::Below
    } else {
        CommandEditorPopupSide::Above
    }
}

#[cfg(test)]
#[test]
fn command_editor_popup_side_chooses_from_editor_cursor_position() {
    assert_eq!(
        command_editor_popup_side_for_row(3, 24),
        CommandEditorPopupSide::Below
    );
    assert_eq!(
        command_editor_popup_side_for_row(12, 24),
        CommandEditorPopupSide::Above
    );
}

pub fn truncate_command_label(
    text: &str,
    max_cells: usize,
) -> String {
    let mut output = String::new();
    let mut cells = 0;
    for grapheme in text.graphemes(true) {
        let width = unicode_width::UnicodeWidthStr::width(grapheme);
        if grapheme.contains(['\n', '\r']) || cells + width > max_cells {
            break;
        }
        output.push_str(grapheme);
        cells += width;
    }
    output
}

pub fn command_cursor_shape(
    default: config41::CursorShape,
    editor: Option<&commands41::CommandLineView>,
) -> config41::CursorShape {
    editor.map_or(default, |editor| match editor.cursor_style {
        commands41::CommandEditorCursorStyle::Block => config41::CursorShape::Block,
        commands41::CommandEditorCursorStyle::Beam => config41::CursorShape::Beam,
    })
}

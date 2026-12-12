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

pub fn terminal_cell_pitch(
    available: u32,
    nominal: u32,
    total_rows: u32,
    find_open: bool,
) -> f32 {
    if find_open {
        available.max(1) as f32 / total_rows.saturating_add(1) as f32
    } else {
        fitted_cell_pitch(available, nominal)
    }
}

pub fn compute_gutter_width(cell_width: u32) -> u32 {
    (cell_width / 3).max(12)
}

pub fn tab_bar_height(cell_height: u32) -> u32 {
    cell_height.saturating_add(cell_height.div_ceil(2))
}

/// Center a scaled wallpaper over the window, keeping fractional crop edges.
pub fn wallpaper_cover_rect(
    [window_w, window_h]: [f32; 2],
    [image_w, image_h]: [f32; 2],
) -> [f32; 4] {
    let image_w = image_w.max(1.0);
    let image_h = image_h.max(1.0);
    let scale = (window_w / image_w).max(window_h / image_h);
    let width = (scale * image_w).max(window_w);
    let height = (scale * image_h).max(window_h);
    [
        (window_w - width) * 0.5,
        (window_h - height) * 0.5,
        width,
        height,
    ]
}

pub struct FrameLayout {
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
    pub gutter_px: f32,
    pub tab_bar_h: f32,
    pub block_y_offset: f32,
}

#[derive(Clone, Copy)]
pub struct ClipRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// Kitty images below this value are behind explicit cell backgrounds.
pub const IMAGE_CELL_BACKGROUND_Z: i32 = -1_073_741_824;

pub fn image_render_order(
    left: &VisibleImage,
    right: &VisibleImage,
    layout: &FrameLayout,
) -> Ordering {
    let (left_x, left_y, _, _) = layout.image_rect(left);
    let (right_x, right_y, _, _) = layout.image_rect(right);
    left.z_index
        .cmp(&right.z_index)
        .then_with(|| {
            left.kitty_image_id
                .unwrap_or(u32::MAX)
                .cmp(&right.kitty_image_id.unwrap_or(u32::MAX))
        })
        .then_with(|| left_y.total_cmp(&right_y))
        .then_with(|| left_x.total_cmp(&right_x))
        .then_with(|| left.placement_order.cmp(&right.placement_order))
        .then_with(|| left.clip_cell.cmp(&right.clip_cell))
}

impl ClipRect {
    pub fn for_image(
        mut self,
        image: &terminal41::VisibleImage,
        layout: &FrameLayout,
    ) -> Self {
        if image.clipped_top_px != 0 {
            let (_, y, _, _) = layout.image_rect(image);
            self.top = self.top.max(y + image.clipped_top_px as f32);
        }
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
    pub fn terminal_image_clip(
        &self,
        snap: &TermSnapshot,
        width: f32,
        height: f32,
    ) -> ClipRect {
        let rows = snap.viewport_rows;
        let top = if sticky_prompt_row_at_top(0, snap) {
            self.tab_bar_h + self.cell_h
        } else {
            self.tab_bar_h
        };
        ClipRect {
            left: self.gutter_px,
            top,
            right: width.min(self.gutter_px + snap.viewport_cols as f32 * self.cell_w),
            bottom: height.min(self.tab_bar_h + rows as f32 * self.cell_h),
        }
    }

    pub fn image_rect(
        &self,
        image: &VisibleImage,
    ) -> (f32, f32, f32, f32) {
        let (x_offset, y_offset, width, height) = image.cell_fit.map_or_else(
            || {
                (
                    image.cell_x_offset as f32,
                    image.cell_y_offset as f32,
                    image.display_width as f32,
                    image.display_height as f32,
                )
            },
            |fit| {
                let [_, _, source_w, source_h] = image.source_bounds();
                let (source_w, source_h) = (source_w.max(1) as f32, source_h.max(1) as f32);
                let box_w = (fit.columns != 0)
                    .then_some((fit.columns as f32 * self.cell_w - fit.x_offset as f32).max(0.0));
                let box_h = (fit.rows != 0)
                    .then_some((fit.rows as f32 * self.cell_h - fit.y_offset as f32).max(0.0));
                let scale = match (box_w, box_h) {
                    (Some(w), Some(h)) => (w / source_w).min(h / source_h),
                    (Some(w), None) => w / source_w,
                    (None, Some(h)) => h / source_h,
                    (None, None) => 1.0,
                };
                let (w, h) = (source_w * scale, source_h * scale);
                (
                    fit.x_offset as f32 + (box_w.unwrap_or(w) - w) * 0.5,
                    fit.y_offset as f32 + (box_h.unwrap_or(h) - h) * 0.5,
                    w,
                    h,
                )
            },
        );
        (
            image.screen_col as f32 * self.cell_w + self.gutter_px + x_offset,
            image.screen_row as f32 * self.cell_h + self.tab_bar_h + self.block_y_offset + y_offset
                - image.clipped_top_px as f32,
            width,
            height + image.clipped_top_px as f32,
        )
    }

    pub fn for_snapshot(
        fonts: &font41::FontSystem,
        gutter: u32,
        tab_bar_visible: bool,
        window_height: u32,
        snap: &TermSnapshot,
    ) -> Self {
        let mut layout = Self::new(fonts, gutter, tab_bar_visible, window_height);
        layout.cell_h = terminal_cell_pitch(
            window_height.saturating_sub(layout.tab_bar_h as u32),
            fonts.cell_height,
            snap.total_rows,
            snap.search_active,
        );
        layout
    }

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
    snap: &TermSnapshot,
) -> (f32, f32, f32, f32) {
    let mut layout = FrameLayout::for_snapshot(fonts, gutter, tab_bar_visible, window_height, snap);
    apply_terminal_layout_offsets(&mut layout, snap);
    cursor_cell_rect(snap, cursor, &layout)
}

pub fn cursor_cell_rect(
    snap: &TermSnapshot,
    cursor: (u32, u32),
    layout: &FrameLayout,
) -> (f32, f32, f32, f32) {
    let (row, col) = cursor;
    let row_snapshot = snap.rows.iter().find(|item| item.screen_row == row);
    let cell_w = row_snapshot.map_or(layout.cell_w, |row| physical_cell_width(row, layout));
    (
        col as f32 * cell_w + layout.gutter_px,
        snapshot_row_y(row, snap, layout),
        cell_w,
        layout.cell_h,
    )
}

pub(crate) fn physical_cell_width(
    row: &RowSnapshot,
    layout: &FrameLayout,
) -> f32 {
    layout.cell_w * f32::from(row.line_attr.text_layout().0.columns_per_cell())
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
    row as f32 * layout.cell_h + layout.tab_bar_h + layout.block_y_offset
}

pub fn snapshot_row_y(
    row: u32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> f32 {
    let terminal_offset = if snapshot_row_is_fixed(row, snap) {
        0.0
    } else {
        layout.block_y_offset
    };
    row as f32 * layout.cell_h + layout.tab_bar_h + terminal_offset
}

/// Map a stored row to a viewport row, including the bottom alignment of a
/// short primary screen.
pub fn snapshot_display_row(
    row: u32,
    snap: &TermSnapshot,
    block_offset: u32,
) -> u32 {
    if snapshot_row_is_fixed(row, snap) {
        row
    } else {
        row.saturating_add(block_offset)
    }
}

fn snapshot_row_is_fixed(
    row: u32,
    snap: &TermSnapshot,
) -> bool {
    snap.status_line_row == Some(row) || sticky_prompt_row_at_top(row, snap)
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
    rows: &[std::sync::Arc<RowSnapshot>],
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
    snap.viewport_rows
        .saturating_sub(terminal_row_count.max(1) as u32)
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
    block_y_offset_rows
}

pub fn command_completion_layout(
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> Option<CommandCompletionLayout> {
    let (cursor_row, cursor_col) = snap.cursor?;
    let (x, y, _, _) = cursor_cell_rect(snap, (cursor_row, cursor_col), layout);
    let block_offset_rows = (layout.block_y_offset / layout.cell_h).round().max(0.0) as u32;
    Some(CommandCompletionLayout {
        x,
        y,
        cursor_row: cursor_row.saturating_add(block_offset_rows),
        cols: snap
            .viewport_cols
            .saturating_sub(((x - layout.gutter_px) / layout.cell_w).round() as u32)
            as usize,
    })
}

pub fn status_border_thickness(cell_height: f32) -> f32 {
    1.0_f32.max((cell_height * 0.04).round())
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
    let mut cells = 0;
    let mut ellipsis_at = 0;
    for (offset, grapheme) in text.grapheme_indices(true) {
        let width = crate::text::chrome_grapheme_width(grapheme);
        if grapheme.contains(['\n', '\r']) || cells + width > max_cells {
            return if max_cells == 0 {
                String::new()
            } else {
                format!("{}\u{2026}", &text[..ellipsis_at])
            };
        }
        cells += width;
        if cells < max_cells {
            ellipsis_at = offset + grapheme.len();
        }
    }
    text.to_owned()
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

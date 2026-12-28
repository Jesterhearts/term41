use std::borrow::Borrow;
use std::cmp::Ordering;

use config41::CursorShape;
use terminal41::ImageCellFit;
use terminal41::ItermCellFit;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
pub use view41::compute_gutter_width;
pub use view41::fitted_cell_pitch;
pub use view41::terminal_cell_pitch;
pub use view41::terminal_columns;

pub fn tab_bar_height(cell_height: u32) -> u32 {
    cell_height.saturating_add(cell_height.div_ceil(2))
}

/// Fit whole cells after reserving space for the window's tab bar and gutter.
/// Even a zero-sized window yields a minimum grid of one column and one row.
pub fn window_grid_dimensions(
    fonts: &font41::FontSystem,
    gutter_enabled: bool,
    (width, height): (u32, u32),
) -> (u32, u32) {
    view41::view_grid_dimensions(
        fonts,
        gutter_enabled,
        (
            width,
            height.saturating_sub(tab_bar_height(fonts.cell_height())),
        ),
    )
}

#[cfg(test)]
#[test]
fn window_grid_dimensions_reserve_chrome_and_keep_a_minimum_grid() {
    let mut fonts = font41::FontSystem::embedded(16.0, 1);
    fonts.set_cell_dimensions(8, 16).unwrap();
    assert_eq!(window_grid_dimensions(&fonts, true, (80, 64)), (8, 2));
    assert_eq!(window_grid_dimensions(&fonts, false, (80, 64)), (10, 2));
    assert_eq!(window_grid_dimensions(&fonts, true, (0, 64)), (1, 2));
    assert_eq!(window_grid_dimensions(&fonts, true, (80, 0)), (8, 1));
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
    /// Whether this frame's snapshot reserves row zero for a sticky prompt.
    pub sticky_prompt_at_top: bool,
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

pub struct ImageLayers<'a, T> {
    pub behind_background: &'a [T],
    pub between_background_and_text: &'a [T],
    pub above_text: &'a [T],
}

/// Sort back to front within each layer, preserving input order for ties.
pub fn order_image_layers<'a, T: Borrow<VisibleImage>>(
    images: &'a mut [T],
    layout: &FrameLayout,
) -> ImageLayers<'a, T> {
    images.sort_by(|left, right| image_render_order(left.borrow(), right.borrow(), layout));
    let first_over_background =
        images.partition_point(|image| image.borrow().z_index < IMAGE_CELL_BACKGROUND_Z);
    let (behind_background, above_background) = images.split_at(first_over_background);
    let first_over_text = above_background.partition_point(|image| image.borrow().z_index < 0);
    let (between_background_and_text, above_text) = above_background.split_at(first_over_text);
    ImageLayers {
        behind_background,
        between_background_and_text,
        above_text,
    }
}

pub fn image_render_order(
    left: &VisibleImage,
    right: &VisibleImage,
    layout: &FrameLayout,
) -> Ordering {
    let (left_x, left_y, _, _) = layout.image_rect(left);
    let (right_x, right_y, _, _) = layout.image_rect(right);
    left.z_index
        .cmp(&right.z_index)
        .then_with(|| match (left.kitty_image_id, right.kitty_image_id) {
            (Some(left), Some(right)) => left.cmp(&right),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => left.placement_order.cmp(&right.placement_order),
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
        if image.clipped_top_px != 0
            || matches!(
                image.cell_fit,
                Some(ImageCellFit::Iterm(ItermCellFit { crop: Some(_), .. }))
                    | Some(ImageCellFit::Kitty {
                        trimmed_rows: 1..,
                        ..
                    })
            )
        {
            let rect = layout.image_geometry(image);
            self.top = self.top.max(rect.y + rect.crop);
        }
        if let Some(row) = image.clip_bottom_row {
            self.bottom = self.bottom.min(terminal_row_y(row, layout));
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

struct ImageGeometry {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    crop: f32,
}

impl FrameLayout {
    pub fn chrome_layout(
        &self,
        fonts: &font41::FontSystem,
        gutter: u32,
    ) -> Self {
        Self {
            gutter_px: gutter as f32,
            cell_w: fonts.cell_width() as f32,
            cell_h: fonts.cell_height() as f32,
            ..*self
        }
    }

    pub fn terminal_image_clip(
        &self,
        snap: &TermSnapshot,
        width: f32,
        height: f32,
    ) -> ClipRect {
        let rows = snap.viewport_rows;
        let top = if self.sticky_prompt_at_top {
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
        let rect = self.image_geometry(image);
        (rect.x, rect.y, rect.width, rect.height)
    }

    fn image_geometry(
        &self,
        image: &VisibleImage,
    ) -> ImageGeometry {
        let crop = image.clipped_top_px as f32;
        let unfitted = (
            image.cell_x_offset as f32,
            image.cell_y_offset as f32,
            image.display_width as f32,
            image.display_height as f32 + crop,
            crop,
        );
        let (x, y, width, height, crop) = match image.cell_fit {
            Some(ImageCellFit::Iterm(fit)) => {
                let [_, _, source_w, source_h] = image.source_bounds();
                fit.resized_rect(
                    (source_w, source_h),
                    (image.cell_y_offset, image.display_height),
                    (self.cell_w, self.cell_h),
                )
                .unwrap_or(unfitted)
            }
            Some(fit @ ImageCellFit::Kitty { .. }) => {
                let [_, _, source_w, source_h] = image.source_bounds();
                let (x, y, w, h) = fit
                    .kitty_rect((source_w, source_h), (self.cell_w, self.cell_h))
                    .unwrap();
                (x, y.max(0.0), w, h, (-y).max(0.0))
            }
            _ => unfitted,
        };
        ImageGeometry {
            x: image.screen_col as f32 * self.cell_w + self.gutter_px + x,
            y: image.screen_row as f32 * self.cell_h + self.tab_bar_h + self.block_y_offset + y
                - crop,
            width,
            height,
            crop,
        }
    }

    pub fn snapshot_row_pitch(
        nominal_height: u32,
        tab_bar_visible: bool,
        window_height: u32,
        snap: &TermSnapshot,
    ) -> f32 {
        let tab_bar = if tab_bar_visible {
            tab_bar_height(nominal_height)
        } else {
            0
        };
        terminal_cell_pitch(
            window_height.saturating_sub(tab_bar),
            nominal_height,
            snap.total_rows,
            snap.search_active,
        )
    }

    pub fn for_snapshot(
        fonts: &font41::FontSystem,
        gutter: u32,
        tab_bar_visible: bool,
        window_height: u32,
        snap: &TermSnapshot,
    ) -> Self {
        let (gutter, pitch) = terminal_columns(
            fonts.cell_width(),
            gutter,
            snap.viewport_cols,
            snap.on_alt_screen,
        );
        let mut layout = Self::new(fonts, gutter, tab_bar_visible, window_height);
        layout.cell_w = pitch;
        layout.cell_h =
            Self::snapshot_row_pitch(fonts.cell_height(), tab_bar_visible, window_height, snap);
        layout.sticky_prompt_at_top = has_sticky_prompt_at_top(snap);
        layout
    }

    /// Build a `FrameLayout` with block offsets applied using numeric cell
    /// metrics when no `FontSystem` is available (for hit testing overlays).
    pub fn for_snapshot_metrics(
        cell_width: u32,
        cell_height: u32,
        gutter: u32,
        tab_bar_visible: bool,
        window_height: u32,
        snap: &TermSnapshot,
    ) -> Self {
        let (gutter, pitch) =
            terminal_columns(cell_width, gutter, snap.viewport_cols, snap.on_alt_screen);
        let tab_bar = if tab_bar_visible {
            tab_bar_height(cell_height)
        } else {
            0
        };
        let mut layout = Self {
            cell_w: pitch,
            cell_h: Self::snapshot_row_pitch(cell_height, tab_bar_visible, window_height, snap),
            baseline: 0.0,
            gutter_px: gutter as f32,
            tab_bar_h: tab_bar as f32,
            block_y_offset: 0.0,
            sticky_prompt_at_top: has_sticky_prompt_at_top(snap),
        };
        apply_terminal_layout_offsets(&mut layout, snap);
        layout
    }

    /// Return whether any foreground image (`z_index >= 0`) covers `pointer`
    /// inside this layout's clipped terminal image area, using the same
    /// pixel-center boundaries as the hardware and software image painters.
    pub fn foreground_image_contains(
        &self,
        snap: &TermSnapshot,
        images: &[VisibleImage],
        (surface_w, surface_h): (f32, f32),
        pointer: (f32, f32),
    ) -> bool {
        let content = self.terminal_image_clip(snap, surface_w, surface_h);
        images
            .iter()
            .filter(|image| image.z_index >= 0)
            .any(|image| {
                let clip = content.for_image(image, self);
                let (left, top, width, height) = self.image_rect(image);
                let min_x = crate::paint::pixel_edge(left.max(clip.left)) as f32;
                let min_y = crate::paint::pixel_edge(top.max(clip.top)) as f32;
                let max_x = crate::paint::pixel_edge((left + width).min(clip.right)) as f32;
                let max_y = crate::paint::pixel_edge((top + height).min(clip.bottom)) as f32;
                point_in_rect(
                    pointer.0,
                    pointer.1,
                    (min_x, min_y, max_x - min_x, max_y - min_y),
                )
            })
    }

    pub fn new(
        fonts: &font41::FontSystem,
        gutter: u32,
        tab_bar_visible: bool,
        window_height: u32,
    ) -> Self {
        let tab_bar = if tab_bar_visible {
            tab_bar_height(fonts.cell_height())
        } else {
            0
        };
        Self {
            cell_w: fonts.cell_width() as f32,
            cell_h: fitted_cell_pitch(window_height.saturating_sub(tab_bar), fonts.cell_height()),
            baseline: fonts.baseline_offset(),
            gutter_px: gutter as f32,
            tab_bar_h: tab_bar as f32,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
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
    ime_cell_rect(snap, cursor, &layout)
}

pub(crate) fn ime_cell_rect(
    snap: &TermSnapshot,
    (row, col): (u32, u32),
    layout: &FrameLayout,
) -> (f32, f32, f32, f32) {
    let cursor = text_cursor(snap, row, col);
    cursor_cell_rect(snap, (row, cursor.col), layout)
}

pub fn point_in_rect(
    x: f32,
    y: f32,
    (left, top, width, height): (f32, f32, f32, f32),
) -> bool {
    x >= left && x < left + width && y >= top && y < top + height
}

pub struct TextCursor {
    pub rows: std::ops::Range<i32>,
    pub col: u32,
    pub width: u32,
}

impl TextCursor {
    /// Return the anchor column on rows covered by the cursor.
    /// An underline only covers the last row of the glyph.
    pub fn column_on_row(
        &self,
        row: u32,
        shape: CursorShape,
    ) -> Option<u32> {
        let row = row as i32;
        (self.rows.contains(&row) && (shape != CursorShape::Underline || row == self.rows.end - 1))
            .then_some(self.col)
    }
}

pub(crate) fn text_columns(
    row: &RowSnapshot,
    col: u32,
) -> std::ops::Range<u32> {
    if let Some(slice) = row.sized_text_at(col as usize) {
        return slice.col as u32..(slice.col + slice.width) as u32;
    }
    let anchor = if col > 0
        && row
            .cells
            .get(col as usize)
            .is_some_and(|cell| cell.is_empty())
        && row
            .cells
            .get(col as usize - 1)
            .is_some_and(|cell| !cell.is_empty() && cell != " ")
    {
        col - 1
    } else {
        col
    };
    let wide = row
        .cells
        .get(anchor as usize)
        .is_some_and(|cell| !cell.is_empty() && cell != " ")
        && row
            .cells
            .get(anchor as usize + 1)
            .is_some_and(|cell| cell.is_empty());
    anchor..anchor + 1 + u32::from(wide)
}

pub fn text_cursor(
    snap: &TermSnapshot,
    row: u32,
    col: u32,
) -> TextCursor {
    let at_cursor_row = |snap_row: &&std::sync::Arc<RowSnapshot>| {
        snap_row.screen_row == row && !snap_row.sticky_prompt
    };
    let snap_row = snap
        .rows
        .get(row as usize)
        .filter(at_cursor_row)
        .or_else(|| snap.rows.iter().find(at_cursor_row));
    let slice = snap_row.and_then(|snap_row| snap_row.sized_text_at(col as usize));
    if let Some(slice) = slice {
        let top = row as i32 - i32::from(slice.row_offset);
        TextCursor {
            rows: top..top + i32::from(slice.size.rows()),
            col: slice.col as u32,
            width: slice.width as u32,
        }
    } else {
        let columns = snap_row.map_or(col..col + 1, |row| text_columns(row, col));
        TextCursor {
            rows: row as i32..row as i32 + 1,
            col: columns.start,
            width: columns.end - columns.start,
        }
    }
}

pub fn cursor_cell_rect(
    snap: &TermSnapshot,
    cursor: (u32, u32),
    layout: &FrameLayout,
) -> (f32, f32, f32, f32) {
    let row_snapshot = snap.rows.iter().find(|item| item.screen_row == cursor.0);
    cursor_cell_rect_with_row(snap, cursor, row_snapshot.map(AsRef::as_ref), layout)
}

fn cursor_cell_rect_with_row(
    snap: &TermSnapshot,
    cursor: (u32, u32),
    row_snapshot: Option<&RowSnapshot>,
    layout: &FrameLayout,
) -> (f32, f32, f32, f32) {
    let (row, col) = cursor;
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
    terminal_row_y(row, &snapshot_row_layout(row, snap, layout))
}

/// Nominal row edges before clipping. A fixed row uses its own grid for both
/// edges, even when the following row belongs to the shifted grid.
pub fn snapshot_row_y_edges(
    row: u32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> (f32, f32) {
    let row_layout = snapshot_row_layout(row, snap, layout);
    (
        terminal_row_y(row, &row_layout),
        terminal_row_y(row + 1, &row_layout),
    )
}

pub fn snapshot_row_clip_bottom(
    row: u32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
    surface_bottom: f32,
) -> f32 {
    match snap.status_line_row {
        Some(status) if status != row => surface_bottom.min(snapshot_row_y(status, snap, layout)),
        _ => surface_bottom,
    }
}

fn snapshot_row_layout(
    row: u32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> FrameLayout {
    let block_y_offset = if row_is_fixed(row, snap.status_line_row, layout.sticky_prompt_at_top) {
        0.0
    } else {
        layout.block_y_offset
    };
    FrameLayout {
        block_y_offset,
        ..*layout
    }
}

/// Map a stored row to a viewport row, including the bottom alignment of a
/// short primary screen.
pub fn snapshot_display_row(
    row: u32,
    snap: &TermSnapshot,
    block_offset: u32,
) -> u32 {
    let sticky_prompt = row == 0 && has_sticky_prompt_at_top(snap);
    display_row(row, snap.status_line_row, sticky_prompt, block_offset)
}

fn display_row(
    row: u32,
    status_line_row: Option<u32>,
    sticky_prompt_at_top: bool,
    block_offset: u32,
) -> u32 {
    if row_is_fixed(row, status_line_row, sticky_prompt_at_top) {
        row
    } else {
        row.saturating_add(block_offset)
    }
}

fn row_is_fixed(
    row: u32,
    status_line_row: Option<u32>,
    sticky_prompt_at_top: bool,
) -> bool {
    status_line_row == Some(row) || row == 0 && sticky_prompt_at_top
}

fn has_sticky_prompt_at_top(snap: &TermSnapshot) -> bool {
    snap.rows
        .iter()
        .any(|row| row.screen_row == 0 && row.sticky_prompt)
}

pub fn row_hidden_by_sticky_prompt(
    snap_row: &RowSnapshot,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> bool {
    if snap_row.sticky_prompt || snap.status_line_row == Some(snap_row.screen_row) {
        return false;
    }
    if !layout.sticky_prompt_at_top {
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
    command_editor: Option<&'a command_data41::CommandLineView>,
    snap: &TermSnapshot,
) -> Option<&'a command_data41::CommandLineView> {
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

pub(crate) fn command_completion_layout(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    cursor: (u32, u32),
    row_snapshot: Option<&RowSnapshot>,
) -> CommandCompletionLayout {
    let (x, y, _, _) = cursor_cell_rect_with_row(snap, cursor, row_snapshot, layout);
    let block_offset_rows = (layout.block_y_offset / layout.cell_h).round().max(0.0) as u32;
    CommandCompletionLayout {
        x,
        y,
        cursor_row: display_row(
            cursor.0,
            snap.status_line_row,
            layout.sticky_prompt_at_top,
            block_offset_rows,
        ),
        cols: snap
            .viewport_cols
            .saturating_sub(((x - layout.gutter_px) / layout.cell_w).round() as u32)
            as usize,
    }
}

pub fn status_border_thickness(cell_height: f32) -> f32 {
    1.0_f32.max((cell_height * 0.04).round())
}

pub(crate) fn command_completion_popup(
    completion: &CommandCompletionLayout,
    candidate_count: usize,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> Option<(f32, usize)> {
    if completion.cursor_row >= snap.viewport_rows {
        return None;
    }
    let above = completion.cursor_row as usize;
    let below = (snap.viewport_rows - completion.cursor_row - 1) as usize;
    let visible_rows = candidate_count.min(above.max(below));
    if visible_rows == 0 {
        return None;
    }
    let y = if below >= above {
        completion.y + layout.cell_h
    } else {
        completion.y - visible_rows as f32 * layout.cell_h
    };
    Some((y, visible_rows))
}

pub fn command_cursor_shape(
    default: config41::CursorShape,
    editor: Option<&command_data41::CommandLineView>,
) -> config41::CursorShape {
    editor.map_or(default, |editor| match editor.cursor_style {
        command_data41::CommandEditorCursorStyle::Block => config41::CursorShape::Block,
        command_data41::CommandEditorCursorStyle::Beam => config41::CursorShape::Beam,
    })
}

#[cfg(test)]
mod image_tests {
    use terminal41::test_support::TestTerm;
    use terminal41::view::SearchAction;
    use utils41::Instant;

    use super::*;

    const PNG: &str = concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
        "iZk9HQAAAABJRU5ErkJggg==",
    );

    #[test]
    fn image_layers_sort_and_partition_at_both_z_boundaries() {
        let mut term = TestTerm::new_80x24();
        place(&mut term, "width=1;height=1");
        let original = image(&term);
        let mut images =
            [0, -1, -1_073_741_825, i32::MAX, i32::MIN, -1_073_741_824].map(|z_index| {
                VisibleImage {
                    z_index,
                    ..original.clone()
                }
            });
        let layers = order_image_layers(&mut images, &layout(8.0, 16.0));
        let z_indices = |layer: &[VisibleImage]| -> Vec<_> {
            layer.iter().map(|image| image.z_index).collect()
        };
        assert_eq!(
            z_indices(layers.behind_background),
            [i32::MIN, -1_073_741_825]
        );
        assert_eq!(
            z_indices(layers.between_background_and_text),
            [-1_073_741_824, -1]
        );
        assert_eq!(z_indices(layers.above_text), [0, i32::MAX]);
    }

    fn place(
        term: &mut TestTerm,
        dimensions: &str,
    ) {
        place_png(term, dimensions, PNG);
    }

    fn place_png(
        term: &mut TestTerm,
        dimensions: &str,
        png: &str,
    ) {
        term.process(
            format!("\x1b]1337;File=inline=1;doNotMoveCursor=1;{dimensions}:{png}\x07").as_bytes(),
        );
    }

    fn image(term: &TestTerm) -> VisibleImage {
        terminal41::view::visible_image_sources(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .next()
        .unwrap()
    }

    fn layout(
        cell_w: f32,
        cell_h: f32,
    ) -> FrameLayout {
        FrameLayout {
            cell_w,
            cell_h,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        }
    }

    #[test]
    fn newer_sixel_draws_over_older_sixel_when_anchored_above_or_left() {
        let layout = layout(1.0, 1.0);
        for (cursor, newer_rect) in [
            (b"\x1b[1;2H", (1.0, 0.0, 3.0, 3.0)),
            (b"\x1b[2;1H", (0.0, 1.0, 3.0, 3.0)),
        ] {
            let mut term = TestTerm::new(10, 8, 0, 1, 1);
            term.process(b"\x1b[2;2H\x1bP7;1q\"1;1;3;3#1;2;100;0;0FFF\x1b\\");
            let older = image(&term);
            term.process(cursor);
            term.process(b"\x1bP7;1q\"1;1;3;3#2;2;0;100;0??F\x1b\\");

            let mut images: Vec<_> = terminal41::view::visible_image_sources(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect();
            assert_eq!(images.len(), 2);
            images.reverse();
            images.sort_by(|left, right| image_render_order(left, right, &layout));

            assert_eq!(images[0].id, older.id);
            assert_eq!(layout.image_rect(&images[0]), (1.0, 1.0, 3.0, 3.0));
            assert_eq!(layout.image_rect(&images[1]), newer_rect);
            let pixels = &images[1].image.frames[0].pixels;
            assert_eq!(pixels[4..8], [0, 0, 0, 0]);
            assert_eq!(pixels[8..12], [0, 255, 0, 255]);
        }
    }

    #[test]
    fn kitty_order_keeps_layers_image_ids_and_page_position_before_placement_order() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.process(b"\x1b_Ga=T,i=42,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let original = image(&term);
        let layout = layout(1.0, 1.0);
        let mut newer = original.clone();
        newer.placement_order += 1;
        newer.screen_row -= 1;
        assert_eq!(
            image_render_order(&original, &newer, &layout),
            Ordering::Greater
        );
        newer.screen_row = original.screen_row;
        newer.screen_col -= 1;
        assert_eq!(
            image_render_order(&original, &newer, &layout),
            Ordering::Greater
        );
        newer.kitty_image_id = Some(43);
        assert_eq!(
            image_render_order(&original, &newer, &layout),
            Ordering::Less
        );
        newer.z_index = -1;
        assert_eq!(
            image_render_order(&original, &newer, &layout),
            Ordering::Greater
        );
    }

    #[test]
    fn image_render_order_uses_page_position_within_z_index() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.process(b"\x1b_Ga=T,i=42,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let original = image(&term);
        let layout = layout(10.0, 20.0);
        let mut images = [(1, 0, 8, 0), (2, 1, 0, 0), (3, 0, 9, 0), (4, 0, 0, 5)].map(
            |(order, row, col, y_offset)| VisibleImage {
                placement_order: order,
                screen_row: row,
                screen_col: col,
                cell_y_offset: y_offset,
                ..original.clone()
            },
        );
        images.sort_by(|left, right| image_render_order(left, right, &layout));

        assert_eq!(images.map(|image| image.placement_order), [1, 3, 4, 2]);
    }

    #[test]
    fn maximum_kitty_id_sorts_before_non_kitty_placements_transitively() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.process(b"\x1b[2;1H\x1b_Ga=T,i=4294967295,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let kitty = image(&term);
        assert_eq!(kitty.kitty_image_id, Some(u32::MAX));

        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.process(b"\x1b[3;1H");
        place(&mut term, "width=1;height=1");
        let older = image(&term);
        let mut newer = older.clone();
        newer.screen_row = 0;
        newer.placement_order += 1;

        let layout = layout(1.0, 1.0);
        for (left, right) in [(&kitty, &older), (&older, &newer), (&kitty, &newer)] {
            assert_eq!(
                image_render_order(left, right, &layout),
                Ordering::Less,
                "expected row {} to sort before row {}",
                left.screen_row,
                right.screen_row,
            );
        }
    }

    #[test]
    fn find_pitch_refits_cell_heights_without_scaling_pixel_bounds() {
        let pitch = terminal_cell_pitch(64, 16, 4, true);
        let cases = [
            (
                "width=6;height=4;preserveAspectRatio=0",
                (0.0, 0.0, 48.0, 4.0 * pitch),
            ),
            (
                "width=60px;height=4;preserveAspectRatio=0",
                (0.0, 0.0, 60.0, 4.0 * pitch),
            ),
            (
                "width=6;height=47px;preserveAspectRatio=0",
                (0.0, 0.0, 48.0, 47.0),
            ),
            (
                "width=60px;height=47px;preserveAspectRatio=0",
                (0.0, 0.0, 60.0, 47.0),
            ),
            (
                "width=40px;height=4",
                (0.0, (4.0 * pitch - 40.0) / 2.0, 40.0, 40.0),
            ),
            (
                "width=60px;height=4",
                ((60.0 - 4.0 * pitch) / 2.0, 0.0, 4.0 * pitch, 4.0 * pitch),
            ),
            (
                "width=6;height=auto",
                ((48.0 - 3.0 * pitch) / 2.0, 0.0, 3.0 * pitch, 3.0 * pitch),
            ),
            ("width=auto;height=4", (0.0, 0.0, 4.0 * pitch, 4.0 * pitch)),
            (
                "width=75%;height=4;preserveAspectRatio=0",
                (0.0, 0.0, 60.0, 4.0 * pitch),
            ),
        ];
        for (dimensions, rect) in cases {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            place(&mut term, dimensions);
            assert_eq!(
                layout(8.0, pitch).image_rect(&image(&term)),
                rect,
                "{dimensions}"
            );
        }
    }

    #[test]
    fn expanded_pitch_refits_cell_heights_without_scaling_pixel_bounds() {
        let pitch = terminal_cell_pitch(79, 16, 4, false);
        let cases = [
            (
                "width=6;height=4;preserveAspectRatio=0",
                (0.0, 0.0, 48.0, 4.0 * pitch),
            ),
            (
                "width=60px;height=4;preserveAspectRatio=0",
                (0.0, 0.0, 60.0, 4.0 * pitch),
            ),
            (
                "width=6;height=4",
                (0.0, (4.0 * pitch - 48.0) / 2.0, 48.0, 48.0),
            ),
            (
                "width=60px;height=4",
                (0.0, (4.0 * pitch - 60.0) / 2.0, 60.0, 60.0),
            ),
            (
                "width=60px;height=3",
                ((60.0 - 3.0 * pitch) / 2.0, 0.0, 3.0 * pitch, 3.0 * pitch),
            ),
            ("width=auto;height=4", (0.0, 0.0, 4.0 * pitch, 4.0 * pitch)),
            ("width=6;height=auto", (0.0, 0.0, 48.0, 48.0)),
            ("width=6;height=47px", (0.0, 0.0, 47.0, 47.0)),
            (
                "width=60px;height=47px;preserveAspectRatio=0",
                (0.0, 0.0, 60.0, 47.0),
            ),
        ];
        for (dimensions, rect) in cases {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            place(&mut term, dimensions);
            assert_eq!(
                layout(8.0, pitch).image_rect(&image(&term)),
                rect,
                "{dimensions}"
            );
        }
    }

    #[test]
    fn fractional_columns_refit_iterm_cell_widths_but_keep_pixel_widths() {
        for (dimensions, expected) in [
            (
                "width=6;height=3;preserveAspectRatio=0",
                (0.0, 0.0, 57.0, 48.0),
            ),
            ("width=6;height=3", (4.5, 0.0, 48.0, 48.0)),
            (
                "width=6;height=32px;preserveAspectRatio=0",
                (0.0, 0.0, 57.0, 32.0),
            ),
            ("width=48px;height=3", (0.0, 0.0, 48.0, 48.0)),
        ] {
            let mut term = TestTerm::new(8, 4, 0, 16, 8);
            place(&mut term, dimensions);
            assert_eq!(
                layout(9.5, 16.0).image_rect(&image(&term)),
                expected,
                "{dimensions}"
            );
        }
    }

    #[test]
    fn expanded_pitch_does_not_resize_an_iterm_image_with_only_a_cell_width() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        place_png(
            &mut term,
            "width=1;height=auto",
            concat!(
                "iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAYAAACddGYaAAAAEUlEQVR4nGP4z8DwH4YZkDkA",
                "m34L9XKwuTwAAAAASUVORK5CYII=",
            ),
        );
        let image = image(&term);
        let pitch = terminal_cell_pitch(79, 16, 4, false);
        assert_eq!(layout(8.0, pitch).image_rect(&image), (0.0, 0.0, 8.0, 5.0));
    }

    #[test]
    fn expanded_pitch_keeps_the_visible_tail_of_a_scrolled_iterm_image() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        place(&mut term, "width=50px;height=4");
        term.process(b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6");
        let pitch = terminal_cell_pitch(79, 16, 4, false);
        let images = |term: &TestTerm| {
            terminal41::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                pitch,
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect::<Vec<_>>()
        };
        let visible = images(&term);
        let [image] = visible.as_slice() else {
            panic!("expected one visible image")
        };
        assert_eq!(image.screen_row, -3);
        let (_, y, _, h) = layout(8.0, pitch).image_rect(image);
        assert_eq!(y + h, 5.25);
        term.process(b"\r\n7");
        assert!(images(&term).is_empty());
    }

    #[test]
    fn find_reveals_a_pixel_image_tail_without_resizing_the_terminal() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        place(&mut term, "width=8px;height=29px;preserveAspectRatio=0");
        term.process(b"\r\n1\r\n2\r\n3\r\n4\r\n5");
        let window_height = tab_bar_height(16) + 64;
        for find_open in [false, true, false] {
            term.update_search(if find_open {
                SearchAction::Open
            } else {
                SearchAction::Close
            });
            let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let snap = output.output_buffer();
            assert_eq!((snap.viewport_rows, snap.viewport_offset), (4, 0));
            assert_eq!(term.cell_height(), 16);
            let pitch = FrameLayout::snapshot_row_pitch(16, true, window_height, snap);
            let images: Vec<_> = terminal41::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                pitch,
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect();
            assert_eq!(images.len(), usize::from(find_open));
            if find_open {
                let image = &images[0];
                assert_eq!(image.screen_row, -2);
                let (_, y, _, h) = layout(8.0, pitch).image_rect(image);
                assert_eq!(h, 29.0);
                assert!(y < 0.0 && y + h > 3.0);
                term.process(b"\x1b[?2026h");
                let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
                let committed = output.output_buffer().synchronized_scene.as_ref().unwrap();
                assert_eq!(committed.images.len(), 1);
                assert_eq!(committed.images[0].id, image.id);
                term.process(b"\x1b[?2026l");
            }
        }
    }

    #[test]
    fn trimmed_kitty_refits_in_find_and_accumulates_crop_across_zoom() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=3,i=7,c=6,r=4,y=1,h=1,C=1;AAAA//8AAP8AAAD/\x1b\\");
        let original = image(&term);
        assert_eq!(original.source_bounds(), [0, 1, 1, 1]);
        assert_eq!(
            layout(8.0, 16.0).image_rect(&original),
            (0.0, 8.0, 48.0, 48.0)
        );
        term.process(b"\x1b[4;1H\n");

        let check = |term: &TestTerm, pitch, fraction: f32, retained_height: f32| {
            let image = image(term);
            assert_eq!(image.id, original.id);
            assert_eq!(image.source_bounds(), original.source_bounds());
            assert_eq!(image.screen_row, 0);
            let layout = layout(term.cell_width() as f32, pitch);
            let (x, y, w, h) = layout.image_rect(&image);
            assert!((-y / h - fraction).abs() < 0.0001);
            assert!((y + h - retained_height).abs() < 0.0001);
            assert!((w - h).abs() < 0.0001);
            assert!((x + w * 0.5 - 3.0 * layout.cell_w).abs() < 0.0001);
            let clip = ClipRect {
                left: 0.0,
                top: -16.0,
                right: 80.0,
                bottom: 64.0,
            };
            assert_eq!(clip.for_image(&image, &layout).top, 0.0);
        };
        for find_open in [false, true, false] {
            term.update_search(if find_open {
                SearchAction::Open
            } else {
                SearchAction::Close
            });
            let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let pitch = FrameLayout::snapshot_row_pitch(16, false, 64, output.output_buffer());
            check(&term, pitch, 1.0 / 6.0, 40.0_f32.min(3.0 * pitch));
        }

        term.set_cell_dimensions(10, 12);
        check(&term, 12.0, 1.0 / 6.0, 36.0);
        term.process(b"\n");
        check(&term, 12.0, 4.0 / 9.0, 24.0);
        check(&term, 9.6, 4.0 / 9.0, 19.2);
        term.set_cell_dimensions(8, 16);
        check(&term, 16.0, 4.0 / 9.0, 48.0 * (1.0 - 4.0 / 9.0));
    }

    #[test]
    fn expanded_pitch_keeps_the_same_top_source_crop() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        place(&mut term, "width=60px;height=3");
        term.process(b"\x1b[4;1H\n");
        let trimmed = image(&term);
        let pitch = terminal_cell_pitch(79, 16, 4, false);
        let expanded = layout(8.0, pitch);
        let (x, y, w, h) = expanded.image_rect(&trimmed);
        assert_eq!((x, w, h), (0.375, 59.25, 59.25));
        assert!((-y / h - 1.0 / 3.0).abs() < 0.001);
        assert!((y + h - 2.0 * pitch).abs() < 0.001);
        let clip = ClipRect {
            left: 0.0,
            top: -16.0,
            right: 80.0,
            bottom: 79.0,
        };
        assert_eq!(clip.for_image(&trimmed, &expanded).top, 0.0);
    }

    #[test]
    fn compressed_and_zoomed_iterm_image_keep_the_same_top_source_crop() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        place(&mut term, "width=40px;height=3");
        term.process(b"\x1b[4;1H\n");
        let trimmed = image(&term);
        let clip = ClipRect {
            left: 0.0,
            top: -16.0,
            right: 80.0,
            bottom: 64.0,
        };
        let compressed = layout(8.0, 10.0);
        let (x, y, w, h) = compressed.image_rect(&trimmed);
        assert!((x - (40.0 - w) * 0.5).abs() < 0.001);
        assert_eq!(w, h);
        assert!((-y / h - 0.3).abs() < 0.001);
        assert!((y + h - 20.0).abs() < 0.001);
        assert_eq!(clip.for_image(&trimmed, &compressed).top, 0.0);
        assert_eq!(
            layout(8.0, 16.0).image_rect(&trimmed),
            (0.0, -12.0, 40.0, 40.0)
        );
        term.set_cell_dimensions(12, 10);
        let zoomed = image(&term);
        assert_eq!(zoomed.id, trimmed.id);
        assert_eq!(
            layout(12.0, 10.0).image_rect(&zoomed),
            (5.0, -9.0, 30.0, 30.0)
        );
    }
}

#[cfg(test)]
mod row_tests {
    use std::sync::Arc;

    use terminal41::test_support::TestTerm;

    use super::*;

    fn snapshot(
        cols: u32,
        rows: u32,
    ) -> TermSnapshot {
        let mut term = TestTerm::new(cols, rows, 0, 20, 10);
        for _ in 1..rows {
            term.process(b"x\r\n");
        }
        term.process(b"x");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        output.output_buffer().as_ref().clone()
    }

    fn prompt_layout(
        snap: &TermSnapshot,
        block_y_offset: f32,
    ) -> FrameLayout {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(10, 20).unwrap();
        let mut layout = FrameLayout::for_snapshot(&fonts, 0, true, 510, snap);
        layout.block_y_offset = block_y_offset;
        layout
    }

    #[test]
    fn terminal_blocks_bottom_align_when_shorter_than_viewport() {
        let mut snap = snapshot(4, 5);
        snap.rows.truncate(2);
        assert_eq!(terminal_block_y_offset_rows(&snap.rows, &snap), 3);
    }

    #[test]
    fn full_height_terminal_blocks_do_not_bottom_align_to_content() {
        let snap = snapshot(4, 5);
        assert_eq!(terminal_block_y_offset_rows(&snap.rows, &snap), 0);
    }

    #[test]
    fn terminal_row_y_includes_block_offset_for_chrome_alignment() {
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 60.0,
            sticky_prompt_at_top: false,
        };

        assert_eq!(terminal_row_y(5, &layout), 180.0);
    }

    #[test]
    fn command_completion_starts_at_shell_cursor_without_reserved_rows() {
        let snap = snapshot(80, 24);
        let caret = (23, 7);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 8.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };

        let completion = command_completion_layout(&snap, &layout, caret, None);
        assert_eq!(completion.x, 78.0);
        assert_eq!(completion.y, 460.0);
        assert_eq!(completion.cols, 73);
    }

    #[test]
    fn status_row_y_ignores_block_offset() {
        let mut snap = snapshot(80, 24);
        snap.status_line_row = Some(24);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 60.0,
            sticky_prompt_at_top: false,
        };

        assert_eq!(snapshot_row_y(23, &snap, &layout), 540.0);
        assert_eq!(snapshot_row_y(24, &snap, &layout), 500.0);
    }

    #[test]
    fn sticky_prompt_row_ignores_block_offset() {
        let mut snap = snapshot(80, 24);
        Arc::make_mut(&mut snap.rows[0]).prompt_start = true;
        Arc::make_mut(&mut snap.rows[0]).sticky_prompt = true;
        let layout = prompt_layout(&snap, 60.0);

        assert_eq!(snapshot_row_y(0, &snap, &layout), layout.tab_bar_h);
        assert_eq!(snapshot_row_y(1, &snap, &layout), layout.tab_bar_h + 80.0);
    }

    #[test]
    fn natural_prompt_row_uses_block_offset() {
        let mut snap = snapshot(80, 24);
        Arc::make_mut(&mut snap.rows[0]).prompt_start = true;
        let layout = prompt_layout(&snap, 60.0);

        assert_eq!(snapshot_row_y(0, &snap, &layout), layout.tab_bar_h + 60.0);
    }

    #[test]
    fn sticky_prompt_only_hides_a_row_that_overlaps_it() {
        let mut snap = snapshot(80, 24);
        Arc::make_mut(&mut snap.rows[0]).prompt_start = true;
        Arc::make_mut(&mut snap.rows[0]).sticky_prompt = true;
        let layout = prompt_layout(&snap, 0.0);

        let mut covered_row = snap.rows[0].as_ref().clone();
        covered_row.sticky_prompt = false;
        assert!(row_hidden_by_sticky_prompt(&covered_row, &snap, &layout));
        assert!(!row_hidden_by_sticky_prompt(&snap.rows[0], &snap, &layout));
        assert!(!row_hidden_by_sticky_prompt(&snap.rows[1], &snap, &layout));

        snap.status_line_row = Some(0);
        assert!(!row_hidden_by_sticky_prompt(&covered_row, &snap, &layout));
    }

    #[test]
    fn command_editor_is_hidden_while_scrolled_back() {
        let mut snap = snapshot(80, 24);
        let view = command_data41::CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: command_data41::CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: None,
            candidates: Vec::new(),
            candidate_index: 0,
        };

        assert!(visible_command_editor(Some(&view), &snap).is_some());

        snap.viewport_offset = 1;
        assert!(visible_command_editor(Some(&view), &snap).is_none());

        snap.viewport_offset = 0;
        snap.command_editor_hidden = true;
        assert!(visible_command_editor(Some(&view), &snap).is_none());
    }
}

use super::cursor::horizontal_absolute;
use super::cursor::vertical_bounds;
use crate::Screen;
use crate::Viewport;
use crate::color::apply_sgr_groups;
use crate::control::ControlState;
use crate::parser::ScreenEdit;
use crate::screen::current_row_display_cols;
use crate::screen::grid;
use crate::screen::palette_sync::sync_screen_erase_defaults;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;
use crate::screen::{
    self,
};

pub(super) fn cancels_wrap(edit: &ScreenEdit<'_>) -> bool {
    matches!(
        edit,
        ScreenEdit::EraseInDisplay { .. }
            | ScreenEdit::EraseInLine { .. }
            | ScreenEdit::SelectiveEraseDisplay { .. }
            | ScreenEdit::SelectiveEraseLine { .. }
            | ScreenEdit::DeleteChars { .. }
            | ScreenEdit::InsertChars { .. }
            | ScreenEdit::EraseChars { .. }
            | ScreenEdit::InsertColumns { .. }
            | ScreenEdit::DeleteColumns { .. }
    )
}

pub(super) fn apply(
    state: ControlState<'_>,
    action: ScreenEdit<'_>,
) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    let modes = state.modes;
    let palette = state.colors.palette;
    let dec_color = state.colors.dec;
    let preserve_top_origin_scrollback = !screen.is_alternate;
    match action {
        ScreenEdit::RepeatLastChar { .. } => unreachable!("REP is applied in slices"),
        ScreenEdit::EraseInDisplay { mode: 22 }
            if scroll::preserves_top_origin_scrollback(screen, preserve_top_origin_scrollback) =>
        {
            screen::ensure_cursor_row_exists(screen, &viewport);
            scroll::scroll_up(
                screen,
                &viewport,
                ScrollRegion::Viewport,
                viewport.rows,
                true,
            );
        }
        ScreenEdit::EraseInDisplay { mode } => {
            let mode = if mode == 22 { 2 } else { mode };
            if mode == 2 {
                crate::graphics::erase_visible_kitty_placements(
                    state.images,
                    screen,
                    state.screens.viewport,
                    (state.screens.cell_width, state.screens.cell_height),
                );
            }
            if mode == 3 && screen::page_memory_active(screen) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::erase_in_display(
                &mut screen.grid,
                &screen.cursor,
                &viewport,
                &mut screen.images,
                mode,
            );
        }
        ScreenEdit::EraseInLine { mode } => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::erase_in_line(
                &mut screen.grid,
                &screen.cursor,
                &viewport,
                &mut screen.images,
                mode,
            );
        }
        ScreenEdit::SetGraphicsRendition { params } => {
            apply_sgr_groups(&mut screen.pen, params, palette);
            sync_screen_erase_defaults(screen, dec_color);
        }
        ScreenEdit::InsertLines { count } => edit_lines(
            screen,
            &viewport,
            LineEdit::Insert,
            count,
            modes.declrmm,
            preserve_top_origin_scrollback,
        ),
        ScreenEdit::DeleteLines { count } => edit_lines(
            screen,
            &viewport,
            LineEdit::Delete,
            count,
            modes.declrmm,
            preserve_top_origin_scrollback,
        ),
        ScreenEdit::DeleteChars { count } => {
            if !(screen.left_margin..=screen.right_margin).contains(&screen.cursor.col) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::delete_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count.max(1),
                screen.right_margin + 1,
            );
        }
        ScreenEdit::InsertChars { count } => {
            if !(screen.left_margin..=screen.right_margin).contains(&screen.cursor.col) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::shift_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count.max(1),
                screen.right_margin + 1,
            );
        }
        ScreenEdit::EraseChars { count } => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::erase_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count.max(1),
            );
        }
        ScreenEdit::ScrollUp { count } => {
            let n = u32::from(count.max(1)).min(screen.scroll_bottom - screen.scroll_top + 1);
            let region = scroll::margin_scroll_region(screen, &viewport);
            if let ScrollRegion::Rows { bottom, .. } = region {
                screen.grid.clear_scroll_bottom_wrap(&viewport, bottom);
            }
            scroll::scroll_up(screen, &viewport, region, n, preserve_top_origin_scrollback);
        }
        ScreenEdit::ScrollDown { count } => {
            let n = u32::from(count.max(1));
            let region = scroll::margin_scroll_region(screen, &viewport);
            scroll::scroll_down(screen, &viewport, region, n);
        }
        ScreenEdit::SetScrollRegion { top, bottom } => {
            let top = top.max(1) as u32 - 1;
            let bottom = bottom
                .filter(|&bottom| bottom != 0)
                .map_or(viewport.rows, u32::from)
                - 1;
            let bottom = bottom.min(viewport.rows - 1);
            if top >= bottom {
                return;
            }
            screen.scroll_top = top;
            screen.scroll_bottom = bottom;
            screen.last_char = None;
            screen.cursor.row = if screen.origin_mode {
                screen.scroll_top
            } else {
                0
            };
            screen.cursor.col =
                horizontal_absolute(screen, 0, current_row_display_cols(screen, &viewport));
        }
        ScreenEdit::SetLeftRightMargins { left, right } => {
            let left = left.max(1) as u32 - 1;
            let right = right
                .filter(|&right| right != 0)
                .map_or(viewport.cols, u32::from)
                - 1;
            if left >= right || right >= viewport.cols {
                return;
            }
            if right != screen.right_margin {
                screen::cancel_saved_interior_margin_wrap(screen, &viewport);
            }
            screen.last_char = None;
            screen.left_margin = left;
            screen.right_margin = right;
            (screen.cursor.row, _) = vertical_bounds(screen, &viewport);
            screen::ensure_cursor_row_exists(screen, &viewport);
            screen.cursor.col =
                horizontal_absolute(screen, 0, current_row_display_cols(screen, &viewport));
        }
        ScreenEdit::SelectiveEraseDisplay { mode } => {
            screen::ensure_cursor_row_exists(screen, state.screens.viewport);
            grid::erase_in_display_selective(
                &mut screen.grid,
                &screen.cursor,
                &viewport,
                &mut screen.images,
                mode,
            );
        }
        ScreenEdit::SelectiveEraseLine { mode } => {
            screen::ensure_cursor_row_exists(screen, state.screens.viewport);
            grid::erase_in_line_selective(
                &mut screen.grid,
                &screen.cursor,
                &viewport,
                &mut screen.images,
                mode,
            );
        }
        ScreenEdit::ScrollLeft { count } | ScreenEdit::ScrollRight { count } => {
            let columns = if modes.declrmm {
                screen.left_margin..screen.right_margin.saturating_add(1).min(viewport.cols)
            } else {
                0..viewport.cols
            };
            let count = i64::from(count.max(1));
            let delta = if matches!(action, ScreenEdit::ScrollLeft { .. }) {
                -count
            } else {
                count
            };
            screen.grid.scroll_horizontally(
                &viewport,
                &mut screen.images,
                screen.scroll_top,
                screen.scroll_bottom,
                columns,
                delta,
            );
        }
        ScreenEdit::InsertColumns { count } | ScreenEdit::DeleteColumns { count } => {
            let (left, right) = if modes.declrmm {
                (screen.left_margin, screen.right_margin)
            } else {
                (0, viewport.cols.saturating_sub(1))
            };
            if !(left..=right).contains(&screen.cursor.col)
                || !(screen.scroll_top..=screen.scroll_bottom).contains(&screen.cursor.row)
            {
                return;
            }
            let edit = if matches!(action, ScreenEdit::InsertColumns { .. }) {
                grid::insert_cols
            } else {
                grid::delete_cols
            };
            edit(
                &mut screen.grid,
                &viewport,
                &mut screen.images,
                screen.cursor.col..right.saturating_add(1).min(viewport.cols),
                screen.scroll_top,
                screen.scroll_bottom,
                count.max(1) as u32,
            );
        }
    }
}

enum LineEdit {
    Insert,
    Delete,
}

fn edit_lines(
    screen: &mut Screen,
    viewport: &Viewport,
    edit: LineEdit,
    count: u16,
    horizontal_margins: bool,
    preserve_top_origin_scrollback: bool,
) {
    let top = screen.cursor.row;
    let bottom = screen.scroll_bottom;
    let left = screen.left_margin;
    let right = screen.right_margin;
    let col = super::visible_cursor_column(screen, viewport);
    if !(screen.scroll_top..=bottom).contains(&top)
        || (horizontal_margins && !(left..=right).contains(&col))
    {
        return;
    }

    // Homing the column cancels pending wrap only when the edit is eligible.
    screen.cursor.col = if horizontal_margins { left } else { 0 };
    screen.last_char = None;

    let count = u32::from(count.max(1));
    let region = if horizontal_margins {
        ScrollRegion::Rectangle { top, bottom }
    } else {
        ScrollRegion::Rows { top, bottom }
    };

    match edit {
        LineEdit::Insert => scroll::scroll_down(screen, viewport, region, count),
        LineEdit::Delete => {
            if !horizontal_margins {
                screen.grid.clear_scroll_bottom_wrap(viewport, bottom);
                if top == 0
                    && scroll::preserves_top_origin_scrollback(
                        screen,
                        preserve_top_origin_scrollback,
                    )
                {
                    let first = screen.grid.ensure_viewport_rows(viewport);
                    let end = first + count.min(bottom + 1) as usize;
                    for row in first..end {
                        grid::sized::erase_intersecting(
                            &mut screen.grid,
                            row,
                            0..usize::MAX,
                            false,
                        );
                    }
                }
            }
            scroll::scroll_up(
                screen,
                viewport,
                region,
                count,
                preserve_top_origin_scrollback,
            );
        }
    }
}

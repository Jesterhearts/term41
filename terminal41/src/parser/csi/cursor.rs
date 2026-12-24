use crate::Screen;
use crate::Viewport;
use crate::control::ControlState;
use crate::cursor::DecCusr;
use crate::parser::CursorAction;
use crate::parser::CursorMove;
use crate::parser::TabClearMode;
use crate::parser::clamp_cursor_to_row_width;
use crate::parser::next_tab_stop;
use crate::parser::prev_tab_stop;
use crate::screen::current_row_display_cols;
use crate::screen::palette_sync::sync_screen_erase_defaults;
use crate::screen::row_display_cols;
use crate::screen::visible_cursor_column;
use crate::screen::{
    self,
};

pub(super) fn apply(
    state: ControlState<'_>,
    action: CursorAction,
) {
    let screen = state.screens.active;
    let physical_viewport = state.screens.viewport;
    let viewport = screen::screen_viewport(screen, physical_viewport);
    let palette = state.colors.palette;
    let dec_color = state.colors.dec;
    let cursor_style = state.cursor.current;
    let default_cursor_style = state.cursor.default;
    match action {
        CursorAction::MoveCursor(movement) => move_main_cursor(screen, &viewport, movement),
        CursorAction::SaveCursor => {
            screen::save_cursor_slot(screen);
        }
        CursorAction::RestoreCursor => {
            screen::restore_cursor_slot(screen, &viewport, palette);
            sync_screen_erase_defaults(screen, dec_color);
        }
        CursorAction::NextPageHome { count } => {
            navigate_page_and_home(screen, &viewport, PageNavigation::Next(count));
        }
        CursorAction::PrevPageHome { count } => {
            navigate_page_and_home(screen, &viewport, PageNavigation::Previous(count));
        }
        CursorAction::TabClear { mode } => {
            let Ok(mode) = TabClearMode::try_from(mode) else {
                return;
            };

            match mode {
                TabClearMode::Current => {
                    let col = visible_cursor_column(screen, &viewport) as usize;
                    if col < screen.tab_stops.len() {
                        screen.tab_stops[col] = false;
                    }
                }
                TabClearMode::All => screen.tab_stops.fill(false),
            }
        }
        CursorAction::SetCursorStyle { style } => {
            if style == 0 {
                *cursor_style = default_cursor_style;
            } else {
                DecCusr::apply(style, cursor_style);
            }
        }
        CursorAction::SelectPage { page } => {
            navigate_page(screen, physical_viewport, PageNavigation::Select(page));
        }
        CursorAction::NextPage { count } => {
            navigate_page(screen, physical_viewport, PageNavigation::Next(count));
        }
        CursorAction::PrevPage { count } => {
            navigate_page(screen, physical_viewport, PageNavigation::Previous(count));
        }
    }
}

pub(super) fn horizontal_absolute(
    screen: &Screen,
    col: u32,
    cols: u32,
) -> u32 {
    let col = if screen.origin_mode {
        (screen.left_margin + col).min(screen.right_margin)
    } else {
        col
    };
    col.min(cols - 1)
}

pub(super) fn vertical_bounds(
    screen: &Screen,
    viewport: &Viewport,
) -> (u32, u32) {
    if screen.origin_mode {
        (screen.scroll_top, screen.scroll_bottom)
    } else {
        (0, viewport.rows - 1)
    }
}

enum PageNavigation {
    Select(u16),
    Next(u16),
    Previous(u16),
}

fn navigate_page<'a>(
    screen: &'a mut Screen,
    viewport: &Viewport,
    navigation: PageNavigation,
) -> Option<&'a mut screen::PageMemory> {
    screen::ensure_page_memory(screen, viewport);
    let page = screen.page_memory.as_ref()?;
    let target = match navigation {
        PageNavigation::Select(number) => u32::from(number.saturating_sub(1)),
        PageNavigation::Next(count) => page.active_page.saturating_add(u32::from(count.max(1))),
        PageNavigation::Previous(count) => page.active_page.saturating_sub(u32::from(count.max(1))),
    };
    screen::select_page(screen, viewport, target)
}

fn navigate_page_and_home(
    screen: &mut Screen,
    viewport: &Viewport,
    navigation: PageNavigation,
) {
    if let Some(page) = navigate_page(screen, viewport, navigation) {
        page.display_top = 0;
    }
    screen.cursor.row = 0;
    screen.cursor.col = 0;
}

fn move_main_cursor(
    screen: &mut Screen,
    viewport: &Viewport,
    movement: CursorMove,
) {
    match movement {
        CursorMove::Up(count) | CursorMove::PreviousLine(count) => {
            let n = u32::from(count.max(1));
            let top = if screen.origin_mode || screen.cursor.row >= screen.scroll_top {
                screen.scroll_top
            } else {
                0
            };
            screen.cursor.row = screen.cursor.row.saturating_sub(n).max(top);
            finish_vertical_move(
                screen,
                viewport,
                matches!(movement, CursorMove::PreviousLine(_)),
            );
        }
        CursorMove::Down(count) | CursorMove::NextLine(count) => {
            let n = u32::from(count.max(1));
            let bottom = if screen.origin_mode || screen.cursor.row <= screen.scroll_bottom {
                screen.scroll_bottom
            } else {
                viewport.rows - 1
            };
            screen.cursor.row = (screen.cursor.row + n).min(bottom);
            finish_vertical_move(
                screen,
                viewport,
                matches!(movement, CursorMove::NextLine(_)),
            );
        }
        CursorMove::Forward(count) => {
            let cols = row_display_cols(screen, viewport, screen.cursor.row);
            let limit = if screen.cursor.col <= screen.right_margin {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + u32::from(count.max(1))).min(limit);
        }
        CursorMove::Backward(count) => {
            crate::parser::move_backward(screen, viewport, count);
        }
        CursorMove::Position { row, col } => {
            let row = u32::from(row.max(1)) - 1;
            let col = u32::from(col.max(1)) - 1;
            let (top, bottom) = vertical_bounds(screen, viewport);
            let target_row = (top + row).min(bottom);
            let cols = row_display_cols(screen, viewport, target_row);
            screen.cursor.row = target_row;
            screen::ensure_cursor_row_exists(screen, viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        CursorMove::LineAbsolute(row) => {
            let row = u32::from(row.max(1)) - 1;
            let (top, bottom) = vertical_bounds(screen, viewport);
            screen.cursor.row = (top + row).min(bottom);
            clamp_cursor_to_row_width(screen, viewport);
        }
        CursorMove::HorizontalAbsolute(col) => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let col = u32::from(col.max(1)) - 1;
            let cols = current_row_display_cols(screen, viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        CursorMove::ForwardRelative(count) => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let cols = row_display_cols(screen, viewport, screen.cursor.row);
            let right = if screen.origin_mode {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + u32::from(count.max(1))).min(right);
        }
        CursorMove::VerticalRelative(count) => {
            let (_, bottom) = vertical_bounds(screen, viewport);
            screen.cursor.row = (screen.cursor.row + u32::from(count.max(1))).min(bottom);
            clamp_cursor_to_row_width(screen, viewport);
        }
        CursorMove::ForwardTab(count) => {
            let (_, cols) = crate::parser::cursor_tab_columns(screen, viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = next_tab_stop(&screen.tab_stops, screen.cursor.col, cols);
                if screen.cursor.col == cols - 1 {
                    break;
                }
            }
        }
        CursorMove::BackwardTab(count) => {
            let (left, _) = crate::parser::cursor_tab_columns(screen, viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = prev_tab_stop(&screen.tab_stops, screen.cursor.col, left);
                if screen.cursor.col == left {
                    break;
                }
            }
        }
    }
}

fn finish_vertical_move(
    screen: &mut Screen,
    viewport: &Viewport,
    home_column: bool,
) {
    if home_column {
        screen.cursor.col = if screen.origin_mode {
            screen.left_margin
        } else {
            0
        };
    }
    clamp_cursor_to_row_width(screen, viewport);
}

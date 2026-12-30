use crate::Screen;
use crate::Viewport;
use crate::control::ControlState;
use crate::cursor::DecCusr;
use crate::parser::BorrowedParams;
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

pub(super) fn save_cursor(state: ControlState<'_>) {
    screen::save_cursor_slot(state.screens.active);
}

pub(super) fn restore_cursor(state: ControlState<'_>) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    screen::restore_cursor_slot(screen, &viewport, state.colors.palette);
    sync_screen_erase_defaults(screen, state.colors.dec);
}

pub(super) fn tab_clear(
    state: ControlState<'_>,
    mode: u16,
) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    match mode {
        0 => {
            let col = visible_cursor_column(screen, &viewport) as usize;
            if col < screen.tab_stops.len() {
                screen.tab_stops[col] = false;
            }
        }
        3 => screen.tab_stops.fill(false),
        _ => {}
    }
}

pub(super) fn set_cursor_style(
    state: ControlState<'_>,
    style: u16,
) {
    if style == 0 {
        *state.cursor.current = state.cursor.default;
    } else {
        DecCusr::apply(style, state.cursor.current);
    }
}

pub(super) enum PageNavigation {
    Select(u16),
    Next(u16),
    Previous(u16),
}

pub(super) fn select_page(
    state: ControlState<'_>,
    navigation: PageNavigation,
) {
    navigate_page(state.screens.active, state.screens.viewport, navigation);
}

pub(super) fn select_page_and_home(
    state: ControlState<'_>,
    navigation: PageNavigation,
) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    if let Some(page) = navigate_page(screen, &viewport, navigation) {
        page.display_top = 0;
    }
    screen.cursor.row = 0;
    screen.cursor.col = 0;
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

pub(super) fn move_cursor(
    state: ControlState<'_>,
    action: char,
    params: BorrowedParams<'_>,
) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    let count = params.group_first(0).unwrap_or(1);
    match action {
        'A' | 'F' => {
            let n = u32::from(count.max(1));
            let top = if screen.origin_mode || screen.cursor.row >= screen.scroll_top {
                screen.scroll_top
            } else {
                0
            };
            screen.cursor.row = screen.cursor.row.saturating_sub(n).max(top);
            finish_vertical_move(screen, &viewport, action == 'F');
        }
        'B' | 'E' => {
            let n = u32::from(count.max(1));
            let bottom = if screen.origin_mode || screen.cursor.row <= screen.scroll_bottom {
                screen.scroll_bottom
            } else {
                viewport.rows - 1
            };
            screen.cursor.row = (screen.cursor.row + n).min(bottom);
            finish_vertical_move(screen, &viewport, action == 'E');
        }
        'C' => {
            let cols = row_display_cols(screen, &viewport, screen.cursor.row);
            let limit = if screen.cursor.col <= screen.right_margin {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + u32::from(count.max(1))).min(limit);
        }
        'D' => {
            crate::parser::move_backward(screen, &viewport, count);
        }
        'H' | 'f' => {
            let row = u32::from(count.max(1)) - 1;
            let col = u32::from(params.group_first(1).unwrap_or(1).max(1)) - 1;
            let (top, bottom) = vertical_bounds(screen, &viewport);
            let target_row = (top + row).min(bottom);
            let cols = row_display_cols(screen, &viewport, target_row);
            screen.cursor.row = target_row;
            screen::ensure_cursor_row_exists(screen, &viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        'd' => {
            let row = u32::from(count.max(1)) - 1;
            let (top, bottom) = vertical_bounds(screen, &viewport);
            screen.cursor.row = (top + row).min(bottom);
            clamp_cursor_to_row_width(screen, &viewport);
        }
        'G' | '`' => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            let col = u32::from(count.max(1)) - 1;
            let cols = current_row_display_cols(screen, &viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        'a' => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            let cols = row_display_cols(screen, &viewport, screen.cursor.row);
            let right = if screen.origin_mode {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + u32::from(count.max(1))).min(right);
        }
        'e' => {
            let (_, bottom) = vertical_bounds(screen, &viewport);
            screen.cursor.row = (screen.cursor.row + u32::from(count.max(1))).min(bottom);
            clamp_cursor_to_row_width(screen, &viewport);
        }
        'I' => {
            let (_, cols) = crate::parser::cursor_tab_columns(screen, &viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = next_tab_stop(&screen.tab_stops, screen.cursor.col, cols);
                if screen.cursor.col == cols - 1 {
                    break;
                }
            }
        }
        'Z' => {
            let (left, _) = crate::parser::cursor_tab_columns(screen, &viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = prev_tab_stop(&screen.tab_stops, screen.cursor.col, left);
                if screen.cursor.col == left {
                    break;
                }
            }
        }
        _ => unreachable!("non-cursor CSI action"),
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

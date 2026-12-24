use smol_str::SmolStr;

use super::CellStyle;
use super::early_wrap_end;
use super::screen_style;
use super::sized;
use super::soft_wrap;
use super::status_shift_chars;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::apply::EmojiPolicy;
use crate::parser::current_row_display_cols;
use crate::screen;
use crate::screen::PrintedCell;
use crate::screen::StatusLine;
use crate::screen::grid;

#[derive(Clone, Copy)]
pub(super) enum WriteTarget {
    Main {
        preserve_top_origin_scrollback: bool,
    },
    Status,
}

pub(super) fn status_emoji_policy(emoji: EmojiPolicy) -> EmojiPolicy {
    // Shell command editing only applies to the main display.
    match emoji {
        EmojiPolicy::Shell => EmojiPolicy::Combine,
        other => other,
    }
}

#[inline(always)]
pub(in crate::parser) fn status_line_mut(screen: &mut Screen) -> Option<&mut StatusLine> {
    screen::status_line_writable(screen)
        .then_some(screen.status_line.as_mut())
        .flatten()
}

#[inline(always)]
fn status_line_ref(screen: &Screen) -> Option<&StatusLine> {
    screen::status_line_writable(screen)
        .then_some(screen.status_line.as_ref())
        .flatten()
}

#[inline(always)]
pub(super) fn target_style(
    screen: &Screen,
    target: WriteTarget,
) -> Option<CellStyle> {
    match target {
        WriteTarget::Main { .. } => Some(screen_style(screen)),
        WriteTarget::Status => status_line_ref(screen).map(|status| CellStyle {
            fg: status.pen.fg,
            fg_index: status.pen.fg_index,
            bg: status.pen.bg,
            bg_index: status.pen.bg_index,
            attrs: status.pen.attrs,
            underline_color: status.pen.underline_color,
            underline_index: status.pen.underline_index,
            link: status.current_hyperlink,
        }),
    }
}

#[inline(always)]
pub(super) fn target_cols(
    screen: &Screen,
    viewport: &Viewport,
    target: WriteTarget,
) -> Option<u32> {
    match target {
        WriteTarget::Main { .. } => Some(main_print_cols(screen, viewport)),
        WriteTarget::Status => status_line_ref(screen).map(|status| status.row.len().max(1)),
    }
}

pub(crate) fn main_print_cols(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    print_cols_at(
        screen,
        current_row_display_cols(screen, viewport),
        screen.cursor.col,
    )
}

pub(super) fn print_cols_at(
    screen: &Screen,
    cols: u32,
    col: u32,
) -> u32 {
    if uses_right_print_margin(screen, col) {
        cols.min(screen.right_margin.saturating_add(1))
    } else {
        cols
    }
}

pub(super) fn uses_right_print_margin(
    screen: &Screen,
    col: u32,
) -> bool {
    // A print at the margin leaves the cursor one column past it.
    // Cursor addressing can reach the same column, but clears the last print.
    col <= screen.right_margin
        || (col == screen.right_margin.saturating_add(1) && screen.last_char.is_some())
}

#[inline(always)]
pub(super) fn target_cursor_col(
    screen: &Screen,
    target: WriteTarget,
) -> Option<u32> {
    match target {
        WriteTarget::Main { .. } => Some(screen.cursor.col),
        WriteTarget::Status => status_line_ref(screen).map(|status| status.cursor.col),
    }
}

#[inline(always)]
pub(super) fn set_target_last_char(
    screen: &mut Screen,
    target: WriteTarget,
    text: SmolStr,
    width: usize,
) {
    let cell = PrintedCell { text, width };
    match target {
        WriteTarget::Main { .. } => screen.last_char = Some(cell),
        WriteTarget::Status => {
            if let Some(status) = status_line_mut(screen) {
                status.last_char = Some(cell);
            }
        }
    }
}

pub(super) fn set_target_last_char_after_in_place_extension(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    text: SmolStr,
    width: usize,
) {
    // Cursor addressing clears last_char. At the first column outside the
    // margin, restoring it would turn an in-place edit into pending wrap.
    if matches!(target, WriteTarget::Main { .. })
        && screen.cursor.col == screen.right_margin + 1
        && screen.last_char.is_none()
        && screen.cursor.col < current_row_display_cols(screen, viewport)
    {
        return;
    }
    set_target_last_char(screen, target, text, width);
}

pub(super) fn target_last_char(
    screen: &Screen,
    target: WriteTarget,
) -> Option<&PrintedCell> {
    match target {
        WriteTarget::Main { .. } => screen.last_char.as_ref(),
        WriteTarget::Status => status_line_ref(screen)?.last_char.as_ref(),
    }
}

#[inline(always)]
pub(super) fn prepare_ascii_cursor(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
) -> bool {
    match target {
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        } => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let cols = main_print_cols(screen, viewport);
            if screen.cursor.col >= cols {
                if screen.autowrap {
                    soft_wrap(screen, viewport, preserve_top_origin_scrollback, None);
                } else {
                    screen.cursor.col = cols - 1;
                }
            }
            sized::skip_lower_slices(screen, viewport, 1, preserve_top_origin_scrollback).is_some()
        }
        WriteTarget::Status => {
            let Some(status) = status_line_mut(screen) else {
                return false;
            };
            let cols = status.row.len().max(1);
            status.cursor.col = status.cursor.col.min(cols - 1);
            true
        }
    }
}

#[inline(always)]
pub(super) fn fit_char_to_target(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    natural_width: usize,
) -> Option<usize> {
    match target {
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        } => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let cols = main_print_cols(screen, viewport);
            let width = natural_width.min(cols as usize);
            if screen.cursor.col + width as u32 > cols {
                if screen.autowrap {
                    let wrap_end = early_wrap_end(screen, viewport, cols as usize);
                    soft_wrap(screen, viewport, preserve_top_origin_scrollback, wrap_end);
                    let remaining =
                        main_print_cols(screen, viewport).saturating_sub(screen.cursor.col);
                    return sized::skip_lower_slices(
                        screen,
                        viewport,
                        natural_width.min(remaining as usize),
                        preserve_top_origin_scrollback,
                    );
                }
                screen.cursor.col = cols.saturating_sub(width as u32);
            }
            sized::skip_lower_slices(screen, viewport, width, preserve_top_origin_scrollback)
        }
        WriteTarget::Status => {
            let status = status_line_mut(screen)?;
            let cols = status.row.len().max(1);
            let width = natural_width.min(cols as usize);
            status.cursor.col = status.cursor.col.min(cols.saturating_sub(width as u32));
            Some(width)
        }
    }
}

#[inline(always)]
pub(super) fn target_shift_chars(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    anchor_col: usize,
    count: usize,
) {
    match target {
        WriteTarget::Main { .. } => {
            let viewport = screen::screen_viewport(screen, viewport);
            let end_col = insert_end_col(screen, &viewport, anchor_col as u32);
            grid::shift_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count as u16,
                end_col,
            );
        }
        WriteTarget::Status => {
            if let Some(status) = status_line_mut(screen) {
                status_shift_chars(status, count);
            }
        }
    }
}

pub(super) fn insert_end_col(
    screen: &Screen,
    viewport: &Viewport,
    anchor_col: u32,
) -> u32 {
    if (screen.left_margin..=screen.right_margin).contains(&anchor_col) {
        screen.right_margin + 1
    } else {
        viewport.cols
    }
}

#[inline(always)]
pub(super) fn target_clear_anchored_cells(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    left_col: usize,
    right_col: usize,
) {
    if !matches!(target, WriteTarget::Main { .. }) {
        return;
    }
    screen::ensure_cursor_row_exists(screen, viewport);
    let row = screen::active_row_index(screen, viewport);
    screen
        .grid
        .track_command_cell_edit(row, left_col..right_col);
    grid::sized::erase_intersecting(&mut screen.grid, row, left_col..right_col, false);
    screen.images.clear_written_cells(row, left_col, right_col);
}

#[inline(always)]
pub(super) fn track_target_cell_edit(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    col: usize,
) {
    if matches!(target, WriteTarget::Main { .. }) {
        let row = screen::active_row_index(screen, viewport);
        screen.grid.track_command_cell_edit(row, col..col + 1);
    }
}

#[inline(always)]
pub(super) fn target_row_mut<'a>(
    screen: &'a mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
) -> Option<&'a mut Row> {
    match target {
        WriteTarget::Main { .. } => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let row = screen::active_row_index(screen, viewport);
            screen.grid.track_selection_row(row);
            Some(&mut screen.grid.rows[row])
        }
        WriteTarget::Status => status_line_mut(screen).map(|status| &mut status.row),
    }
}

#[inline(always)]
pub(super) fn advance_target_cursor(
    screen: &mut Screen,
    target: WriteTarget,
    cols: u32,
) {
    match target {
        WriteTarget::Main { .. } => screen.cursor.col += cols,
        WriteTarget::Status => {
            if let Some(status) = status_line_mut(screen) {
                status.cursor.col += cols;
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WriteContext {
    pub(super) viewport: Viewport,
    pub(super) target: WriteTarget,
    pub(super) insert_mode: bool,
    pub(super) grapheme_mode: bool,
    pub(super) emoji: EmojiPolicy,
}

impl WriteContext {
    #[inline(always)]
    pub(crate) fn new(
        screen: &Screen,
        viewport: &Viewport,
        insert_mode: bool,
        preserve_top_origin_scrollback: bool,
        grapheme_mode: bool,
        emoji: EmojiPolicy,
    ) -> Self {
        let (target, emoji) = if screen::status_line_selected(screen) {
            (WriteTarget::Status, status_emoji_policy(emoji))
        } else {
            (
                WriteTarget::Main {
                    preserve_top_origin_scrollback,
                },
                emoji,
            )
        };
        Self {
            viewport: screen::screen_viewport(screen, viewport),
            target,
            insert_mode,
            grapheme_mode,
            emoji,
        }
    }
}

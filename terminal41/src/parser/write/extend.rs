use smol_str::SmolStr;
use unicode_width::UnicodeWidthStr;

use super::cell::cell_anchor;
use super::cell::cell_style;
use super::cell::cell_width_at;
use super::cell::write_styled_glyph;
use super::grapheme::MAX_CELL_TEXT_BYTES;
use super::grapheme::can_extend_cell;
use super::grapheme::grapheme_width;
use super::grapheme::is_emoji_modifier;
use super::grapheme::is_emoji_modifier_base;
use super::grapheme::is_legacy_emoji_cluster;
use super::grapheme::is_legacy_emoji_zero_width_control;
use super::grapheme::is_regional_indicator;
use super::grapheme::is_single_emoji_modifier;
use super::grapheme::is_single_regional_indicator;
use super::grapheme::should_try_extend_prev_cell;
use super::grapheme::try_combine_cell_text;
use super::sized_predecessor::extend_sized_predecessor;
use super::target::WriteTarget;
use super::target::advance_target_cursor;
use super::target::set_target_last_char;
use super::target::set_target_last_char_after_in_place_extension;
use super::target::target_clear_anchored_cells;
use super::target::target_cols;
use super::target::target_cursor_col;
use super::target::target_row_mut;
use super::target::target_shift_chars;
use super::target::track_target_cell_edit;
use super::wrap::WriteFit;
use super::wrap::skip_lower_slices_in_row;
use super::wrap::wrapped_predecessor;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::apply::EmojiPolicy;
use crate::parser::status::status_line_mut;
use crate::screen;

pub(super) enum ExtensionMode {
    Unicode(crate::AmbiguousWidth),
    Terminal(EmojiPolicy),
    Sized {
        grapheme_mode: bool,
        ambiguous_width: crate::AmbiguousWidth,
    },
}

#[derive(PartialEq, Eq)]
pub(super) enum ExtensionResult {
    Extended,
    Ignored,
    Unchanged,
}

fn classify_grapheme_extension(
    text: &str,
    mode: &ExtensionMode,
) -> Option<GraphemeExtension> {
    match mode {
        ExtensionMode::Unicode(ambiguous) => Some(GraphemeExtension::Unicode(*ambiguous)),
        ExtensionMode::Sized {
            grapheme_mode: true,
            ambiguous_width,
        } => Some(GraphemeExtension::Unicode(*ambiguous_width)),
        ExtensionMode::Terminal(EmojiPolicy::Combine) if is_single_regional_indicator(text) => {
            Some(GraphemeExtension::Flag)
        }
        ExtensionMode::Sized { .. } if text.starts_with('\u{fe0f}') => {
            Some(GraphemeExtension::EmojiPresentation)
        }
        ExtensionMode::Sized { .. } if text.starts_with(is_emoji_modifier) => {
            Some(GraphemeExtension::EmojiModifier)
        }
        ExtensionMode::Terminal(EmojiPolicy::Combine) if text == "\u{fe0f}" => {
            Some(GraphemeExtension::EmojiPresentation)
        }
        ExtensionMode::Terminal(EmojiPolicy::Combine) if is_single_emoji_modifier(text) => {
            Some(GraphemeExtension::EmojiModifier)
        }
        _ => None,
    }
}

pub(super) fn extend_previous_cell(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    text: &str,
    insert_mode: bool,
    mode: ExtensionMode,
) -> ExtensionResult {
    use ExtensionResult::*;
    let preserve_addressed_cursor = !matches!(mode, ExtensionMode::Unicode(_));
    if extend_sized_and_record(
        screen,
        viewport,
        target,
        text,
        insert_mode,
        preserve_addressed_cursor,
    ) {
        return Extended;
    }
    if let ExtensionMode::Terminal(policy) = mode
        && policy != EmojiPolicy::Combine
        && is_legacy_emoji_zero_width_control(text)
    {
        screen.charset.single_shift = None;
        // Preserve selectors and joiners for copying without joining the next
        // pictograph.
        if policy == EmojiPolicy::Legacy
            && let Some((text, width)) = try_extend_prev_cell(screen, viewport, target, text, false)
        {
            set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
            return Extended;
        }
        return Ignored;
    }
    if let Some(extension) = classify_grapheme_extension(text, &mode)
        && extend_grapheme(screen, viewport, target, text, insert_mode, extension)
    {
        return Extended;
    }
    let legacy = match mode {
        ExtensionMode::Unicode(_) => return Unchanged,
        ExtensionMode::Sized { .. } => false,
        ExtensionMode::Terminal(policy) if should_try_extend_prev_cell(text) => {
            policy != EmojiPolicy::Combine
        }
        ExtensionMode::Terminal(_) => return Unchanged,
    };
    if let Some((text, width)) = try_extend_prev_cell(screen, viewport, target, text, legacy) {
        set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
        Extended
    } else {
        Unchanged
    }
}

enum GraphemeExtension {
    Unicode(crate::AmbiguousWidth),
    Flag,
    EmojiPresentation,
    EmojiModifier,
}

fn extend_grapheme(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    scalar: &str,
    insert_mode: bool,
    extension: GraphemeExtension,
) -> bool {
    let end = target_cursor_col(screen, target).unwrap() as usize;
    let cols = target_cols(screen, viewport, target).unwrap() as usize;
    let can_wrap = matches!(target, WriteTarget::Main { .. }) && screen.autowrap;
    let defaults = (
        screen.grid.default_fg,
        screen.grid.default_fg_source,
        screen.grid.default_bg,
        screen.grid.default_bg_source,
    );
    let row = target_row_mut(screen, viewport, target).unwrap();
    let Some(tail) = end.checked_sub(1).filter(|&tail| tail < row.cells.len()) else {
        return false;
    };
    let col = cell_anchor(&row.cells, tail);
    let old_width = cell_width_at(&row.cells, col);
    if row.sized_text_at(tail).is_some()
        || !can_extend_cell(row, col)
        || font41::drcs_cell_text(&row.cells[col]) != row.cells[col]
    {
        return false;
    }
    if col + old_width != end
        || (matches!(extension, GraphemeExtension::Flag)
            && !row.cells[col].ends_with(is_regional_indicator))
        || (matches!(extension, GraphemeExtension::EmojiModifier)
            && !row.cells[col].ends_with(is_emoji_modifier_base))
    {
        return false;
    }
    if row.cells[col].len().saturating_add(scalar.len()) > MAX_CELL_TEXT_BYTES {
        return crate::sized_grapheme_width(scalar) == 0;
    }
    let Some(combined) = try_combine_cell_text(&row.cells[col], scalar) else {
        return false;
    };

    // Keep the occupied width if a selector or combining mark would narrow it.
    let mut width = if row.clipped_wide {
        2
    } else if old_width >= 2 {
        old_width
    } else {
        match extension {
            GraphemeExtension::Unicode(ambiguous) => {
                // Keep cells that were intentionally written as 1 column (for
                // example DEC graphics, 8-bit Latin-1, or narrow policy) from
                // widening solely due to the ambiguous-width policy when a
                // combining mark is attached.
                let effective = if grapheme_width(&row.cells[col], ambiguous) > old_width {
                    crate::AmbiguousWidth::Narrow
                } else {
                    ambiguous
                };
                grapheme_width(&combined, effective).max(old_width)
            }
            GraphemeExtension::Flag => 2,
            GraphemeExtension::EmojiPresentation | GraphemeExtension::EmojiModifier => {
                let width = combined.width().min(2);
                if width <= old_width || width <= row.cells[col].width() {
                    return false;
                }
                width
            }
        }
    };
    let overhang = col + width > cols;
    let next_col = if width > old_width && !overhang {
        skip_lower_slices_in_row(row, col, width, cols)
    } else {
        col
    };
    let skip_lower_slice = next_col != col;
    let style = cell_style(row, col);
    let needs_relocation = overhang || skip_lower_slice;
    let relocation = if needs_relocation && (!overhang || (can_wrap && width <= cols)) {
        WriteFit::relocate_grapheme(screen, viewport, col, width, overhang)
    } else {
        None
    };
    if width == old_width || (needs_relocation && relocation.is_none()) {
        track_target_cell_edit(screen, viewport, target, col);
        let row = target_row_mut(screen, viewport, target).unwrap();
        row.invalidate_kitty_placeholders();
        row.cells[col] = combined.clone();
        if width == 2 && row.len() == 1 {
            row.clipped_wide = true;
        } else {
            width = old_width;
        }
        set_target_last_char_after_in_place_extension(screen, viewport, target, combined, width);
    } else {
        if let Some((fit, fitted_width)) = relocation {
            track_target_cell_edit(screen, viewport, target, col);
            let row = target_row_mut(screen, viewport, target).unwrap();
            row.clear_expanded_range(col..end, defaults.0, defaults.1, defaults.2, defaults.3);
            let preserve_scrollback = match target {
                WriteTarget::Main {
                    preserve_top_origin_scrollback,
                } => preserve_top_origin_scrollback,
                WriteTarget::Status => false,
            };
            fit.apply(
                screen,
                viewport,
                preserve_scrollback,
                overhang.then_some(col),
            );
            width = fitted_width;
            if insert_mode {
                let col = target_cursor_col(screen, target).unwrap() as usize;
                target_shift_chars(screen, viewport, target, col, width);
            }
        } else {
            if insert_mode {
                // Shift the tail using the same margin as the original insert.
                target_shift_chars(screen, viewport, target, col, width - old_width);
            }
            match target {
                WriteTarget::Main { .. } => screen.cursor.col = col as u32,
                WriteTarget::Status => status_line_mut(screen).unwrap().cursor.col = col as u32,
            }
        }
        let col = target_cursor_col(screen, target).unwrap() as usize;
        target_clear_anchored_cells(screen, viewport, target, col, col + width);
        write_styled_glyph(
            target_row_mut(screen, viewport, target).unwrap(),
            col,
            width,
            style,
            &combined,
        );
        advance_target_cursor(screen, target, width as u32);
        set_target_last_char(screen, target, combined, width);
    }
    true
}

fn extend_sized_and_record(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    suffix: &str,
    insert_mode: bool,
    preserve_addressed_cursor: bool,
) -> bool {
    let cursor_col = target_cursor_col(screen, target);
    let Some((text, width)) =
        extend_sized_predecessor(screen, viewport, target, suffix, insert_mode)
    else {
        return false;
    };
    if preserve_addressed_cursor && target_cursor_col(screen, target) == cursor_col {
        set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
    } else {
        set_target_last_char(screen, target, text, width);
    }
    true
}

#[inline(always)]
fn try_extend_prev_cell(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    s: &str,
    legacy_emoji_compatibility: bool,
) -> Option<(SmolStr, usize)> {
    match target {
        WriteTarget::Main { .. } => {
            try_extend_prev_main_cell(screen, viewport, s, legacy_emoji_compatibility)
        }
        WriteTarget::Status => try_extend_prev_status_cell(screen, s, legacy_emoji_compatibility),
    }
}

fn try_extend_prev_main_cell(
    screen: &mut Screen,
    viewport: &Viewport,
    s: &str,
    legacy_emoji_compatibility: bool,
) -> Option<(SmolStr, usize)> {
    let active_row = screen::active_row_index(screen, viewport);
    let (prev_row, tail) = if screen.cursor.col > 0 && screen.cursor.col <= viewport.cols {
        (active_row, (screen.cursor.col - 1) as usize)
    } else if screen.cursor.col == 0 {
        wrapped_predecessor(screen, active_row)?
    } else {
        return None;
    };

    let prev = screen.grid.rows.get(prev_row)?;
    prev.cells.get(tail)?;
    let prev_col = cell_anchor(&prev.cells, tail);

    screen
        .grid
        .track_cell_damage(prev_row, prev_col..prev_col + 1);
    let row = &mut screen.grid.rows[prev_row];
    if row.sized_text_at(prev_col).is_some() {
        return None;
    }
    trace!(
        "Trying to extend previous cell at row {}, col {} with {:?} in {:?}",
        prev_row, prev_col, s, row.cells
    );
    let result = try_extend_row_cell(row, prev_col, s, legacy_emoji_compatibility)?;
    screen
        .grid
        .track_command_cell_edit(prev_row, prev_col..prev_col + 1);
    if prev_row != active_row {
        screen.grid.edits.combined_predecessor_row = Some(screen.grid.total_popped + prev_row);
    }
    Some(result)
}

fn try_extend_prev_status_cell(
    screen: &mut Screen,
    s: &str,
    legacy_emoji_compatibility: bool,
) -> Option<(SmolStr, usize)> {
    let status = status_line_mut(screen)?;
    let tail = (status.cursor.col as usize)
        .checked_sub(1)
        .filter(|&tail| tail < status.row.cells.len())?;
    let col = cell_anchor(&status.row.cells, tail);
    try_extend_row_cell(&mut status.row, col, s, legacy_emoji_compatibility)
}

fn try_extend_row_cell(
    row: &mut Row,
    col: usize,
    s: &str,
    legacy_emoji_compatibility: bool,
) -> Option<(SmolStr, usize)> {
    let prev = row.cells.get(col)?;
    if prev.len().saturating_add(s.len()) > MAX_CELL_TEXT_BYTES {
        return None;
    }
    if !can_extend_cell(row, col) {
        trace!("Previous cell has no printed text, cannot combine");
        return None;
    }
    let combined = try_combine_cell_text(prev, s)?;

    if legacy_emoji_compatibility && is_legacy_emoji_cluster(&combined) {
        trace!("Legacy emoji compatibility blocks combining {:?}", combined);
        return None;
    }

    row.invalidate_kitty_placeholders();
    row.cells[col] = combined.clone();
    Some((combined, cell_width_at(&row.cells, col)))
}

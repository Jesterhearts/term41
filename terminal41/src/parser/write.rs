use font41::attrs::CellAttrs;
use smol_str::SmolStr;
use unicode_width::UnicodeWidthStr;

use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::apply::EmojiPolicy;
use crate::charset;
use crate::color::ColorSource;
use crate::parser::ascii_cell;
use crate::parser::current_row_display_cols;
use crate::screen;
use crate::screen::StatusLine;
use crate::screen::grid;
use crate::screen::row::CellSpace;
use crate::screen::row::blank_cell;
use crate::screen::row::continuation_cell;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;

mod ascii;
mod grapheme;
mod sized;
mod target;
use ascii::debug_assert_printable_ascii_run;
pub(crate) use ascii::paced_ascii_chunk_len;
use ascii::put_ascii_run_fast;
use grapheme::MAX_CELL_TEXT_BYTES;
use grapheme::can_extend_cell;
use grapheme::grapheme_width;
use grapheme::is_emoji_modifier;
use grapheme::is_emoji_modifier_base;
use grapheme::is_legacy_emoji_cluster;
use grapheme::is_legacy_emoji_zero_width_control;
use grapheme::is_regional_indicator;
use grapheme::is_single_emoji_modifier;
use grapheme::is_single_regional_indicator;
use grapheme::is_zero_width_emoji_control;
use grapheme::legacy_emoji_scalar_width_override;
use grapheme::put_grapheme_text;
use grapheme::should_try_extend_prev_cell;
use grapheme::try_combine_cell_text;
use sized::extend_sized_predecessor;
pub(crate) use sized::put_sized_text;
pub(crate) use target::WriteContext;
use target::WriteTarget;
use target::advance_target_cursor;
use target::fit_char_to_target;
use target::insert_end_col;
pub(crate) use target::main_print_cols;
use target::prepare_ascii_cursor;
use target::print_cols_at;
use target::set_target_last_char;
use target::set_target_last_char_after_in_place_extension;
use target::status_emoji_policy;
pub(super) use target::status_line_mut;
use target::target_clear_anchored_cells;
use target::target_cols;
use target::target_cursor_col;
use target::target_last_char;
use target::target_row_mut;
use target::target_shift_chars;
use target::target_style;
use target::track_target_cell_edit;
use target::uses_right_print_margin;

#[derive(Clone, Copy)]
struct CellStyle {
    fg: palette::Srgb<u8>,
    fg_index: ColorSource,
    bg: palette::Srgb<u8>,
    bg_index: ColorSource,
    attrs: CellAttrs,
    underline_color: Option<palette::Srgb<u8>>,
    underline_index: ColorSource,
    link: Option<screen::hyperlink::HyperlinkId>,
}

pub(super) fn status_shift_chars(
    status: &mut StatusLine,
    count: usize,
) {
    let cols = status.row.cells.len();
    let col = status.cursor.col as usize;
    let count = count.min(cols.saturating_sub(col));
    if count == 0 {
        return;
    }
    status.row.shift_cells(
        col..cols,
        col..cols - count,
        col + count,
        (status.pen.fg, status.pen.fg_index),
        (status.pen.bg, status.pen.bg_index),
    );
}

pub(super) fn status_delete_chars(
    status: &mut StatusLine,
    count: usize,
) {
    let cols = status.row.cells.len();
    let col = status.cursor.col as usize;
    let count = count.min(cols.saturating_sub(col));
    if count == 0 {
        return;
    }
    status.row.shift_cells(
        col..cols,
        col + count..cols,
        col,
        (status.pen.fg, status.pen.fg_index),
        (status.pen.bg, status.pen.bg_index),
    );
}

pub(super) fn status_erase_chars(
    status: &mut StatusLine,
    count: usize,
) {
    let cols = status.row.cells.len();
    let col = status.cursor.col as usize;
    let end = (col + count).min(cols);
    status.row.clear_range_styled(
        col..end,
        status.pen.fg,
        status.pen.fg_index,
        status.pen.bg,
        status.pen.bg_index,
    );
}

#[inline(always)]
pub(crate) fn put_ascii_run(
    screen: &mut Screen,
    run: &[u8],
    context: WriteContext,
    widths: Option<&mut font41::GraphemeWidths>,
) {
    if context.grapheme_mode {
        put_grapheme_text(screen, str::from_utf8(run).unwrap(), context, widths);
    } else {
        screen.grapheme_continuation = false;
        put_ascii_run_impl(
            screen,
            &context.viewport,
            context.target,
            run,
            context.insert_mode,
        );
    }
}

#[cfg(test)]
pub(crate) fn put_char(
    screen: &mut Screen,
    viewport: &Viewport,
    s: SmolStr,
    insert_mode: bool,
) {
    let target = WriteTarget::Main {
        preserve_top_origin_scrollback: true,
    };
    put_char_impl(
        screen,
        viewport,
        target,
        s,
        insert_mode,
        EmojiPolicy::Combine,
    );
}

#[inline(always)]
pub(super) fn repeat_main_cell(
    screen: &mut Screen,
    viewport: &Viewport,
    count: u16,
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
    grapheme_mode: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) {
    let target = WriteTarget::Main {
        preserve_top_origin_scrollback,
    };
    repeat_char(
        screen,
        viewport,
        target,
        count,
        insert_mode,
        grapheme_mode,
        legacy_emoji_compatibility,
    );
}

pub(super) fn repeat_status_cell(
    screen: &mut Screen,
    viewport: &Viewport,
    count: u16,
    insert_mode: bool,
    grapheme_mode: bool,
    emoji: EmojiPolicy,
) {
    repeat_char(
        screen,
        viewport,
        WriteTarget::Status,
        count,
        insert_mode,
        grapheme_mode,
        status_emoji_policy(emoji),
    );
}

fn repeat_char(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    count: u16,
    insert_mode: bool,
    grapheme_mode: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) {
    let Some(cell) = target_last_char(screen, target).cloned() else {
        return;
    };
    if !grapheme_mode {
        screen.charset.single_shift = None;
    }
    // OSC 66 can store a larger grapheme than an ordinary cell can hold.
    if cell.text.len() > MAX_CELL_TEXT_BYTES {
        return;
    }
    let width = if grapheme_mode
        || (legacy_emoji_compatibility == EmojiPolicy::Legacy
            && cell.text.chars().any(is_zero_width_emoji_control))
    {
        cell.width
    } else {
        if legacy_emoji_compatibility != EmojiPolicy::Combine
            && is_legacy_emoji_zero_width_control(&cell.text)
        {
            return;
        }
        charset::graphic_width_override(&cell.text)
            .filter(|&width| width == cell.width)
            .or_else(|| legacy_emoji_scalar_width_override(&cell.text, legacy_emoji_compatibility))
            .unwrap_or_else(|| font41::drcs_cell_text(&cell.text).width())
    };
    for _ in 0..count {
        put_char_to_target(
            screen,
            viewport,
            target,
            cell.text.clone(),
            insert_mode,
            Some(width),
        );
    }
}

pub(crate) fn translated_codepoint(
    screen: &mut Screen,
    ch: char,
) -> Option<SmolStr> {
    let cp = ch as u32;
    if (0x20..=0x7E).contains(&cp) {
        if let Some(charset) = screen.charset.take_single_shift_charset() {
            let b = cp as u8;
            return Some(
                charset::translate_ascii_byte(b, charset, screen.nrc_mode, screen.upss)
                    .unwrap_or_else(|| ascii_cell(b)),
            );
        }
        if charset::gl_charset_requires_translation(&screen.charset, screen.nrc_mode) {
            let charset = screen.charset.gl_charset();
            let b = cp as u8;
            return Some(
                charset::translate_ascii_byte(b, charset, screen.nrc_mode, screen.upss)
                    .unwrap_or_else(|| ascii_cell(b)),
            );
        }
        return None;
    }

    screen.charset.single_shift = None;
    None
}

pub(super) fn translated_fill_codepoint(
    screen: &Screen,
    ch: char,
) -> Option<SmolStr> {
    let byte = ch as u8;
    if byte < 0x80 {
        charset::translate_ascii_byte(
            byte,
            screen.charset.gl_charset(),
            screen.nrc_mode,
            screen.upss,
        )
    } else {
        charset::translate_gr_byte(
            byte,
            screen.charset.gr_charset(),
            screen.nrc_mode,
            screen.upss,
        )
    }
}

#[inline(always)]
pub(crate) fn put_printable(
    screen: &mut Screen,
    s: SmolStr,
    context: WriteContext,
    widths: Option<&mut font41::GraphemeWidths>,
) {
    if context.grapheme_mode {
        put_grapheme_text(screen, s.as_str(), context, widths);
    } else {
        screen.grapheme_continuation = false;
        put_printable_impl(
            screen,
            &context.viewport,
            context.target,
            s,
            context.insert_mode,
            context.emoji,
        );
    }
}

#[inline(always)]
pub(crate) fn put_8bit_byte(
    screen: &mut Screen,
    byte: u8,
    context: WriteContext,
) {
    put_8bit_byte_impl(
        screen,
        &context.viewport,
        context.target,
        byte,
        context.insert_mode,
    );
}

#[inline(always)]
pub(crate) fn put_text_run(
    screen: &mut Screen,
    run: &str,
    context: WriteContext,
    widths: Option<&mut font41::GraphemeWidths>,
) {
    if context.grapheme_mode {
        put_grapheme_text(screen, run, context, widths);
    } else {
        screen.grapheme_continuation = false;
        put_text_run_impl(
            screen,
            &context.viewport,
            context.target,
            run,
            context.insert_mode,
            context.emoji,
        );
    }
}

enum GraphemeExtension<'a> {
    Unicode(Option<&'a mut font41::GraphemeWidths>),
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
    extension: GraphemeExtension<'_>,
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
            GraphemeExtension::Unicode(widths) => {
                grapheme_width(&combined, row.attrs[col], widths).max(old_width)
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
        sized::skip_lower_slices_in_row(row, col, width, cols)
    } else {
        col
    };
    let skip_lower_slice = next_col != col;
    let style = cell_style(row, col);
    let needs_relocation = overhang || skip_lower_slice;
    let relocation = if needs_relocation && (!overhang || (can_wrap && width <= cols)) {
        sized::WriteFit::relocate_grapheme(screen, viewport, col, width, overhang)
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

#[inline(always)]
fn put_ascii_run_impl(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    run: &[u8],
    insert_mode: bool,
) {
    if run.is_empty() {
        return;
    }
    debug_assert_printable_ascii_run(run);

    let run = if let Some(charset) = screen.charset.take_single_shift_charset() {
        let b = run[0];
        let ch = charset::translate_ascii_byte(b, charset, screen.nrc_mode, screen.upss)
            .unwrap_or_else(|| ascii_cell(b));
        put_charset_char(
            screen,
            viewport,
            target,
            ch,
            insert_mode,
            EmojiPolicy::Combine,
        );
        &run[1..]
    } else {
        run
    };
    if run.is_empty() {
        return;
    }

    if charset::gl_charset_requires_translation(&screen.charset, screen.nrc_mode) {
        let charset = screen.charset.gl_charset();
        for &b in run {
            let ch = charset::translate_ascii_byte(b, charset, screen.nrc_mode, screen.upss)
                .unwrap_or_else(|| ascii_cell(b));
            put_charset_char(
                screen,
                viewport,
                target,
                ch,
                insert_mode,
                EmojiPolicy::Combine,
            );
        }
        return;
    }

    put_ascii_run_fast(screen, viewport, target, run, insert_mode);
}

#[inline(always)]
fn put_charset_char(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    text: SmolStr,
    insert_mode: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) -> bool {
    if let Some(width) = charset::graphic_width_override(&text) {
        put_char_to_target(screen, viewport, target, text, insert_mode, Some(width))
    } else {
        put_char_impl(
            screen,
            viewport,
            target,
            text,
            insert_mode,
            legacy_emoji_compatibility,
        )
    }
}

#[inline(always)]
fn put_char_impl(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    s: SmolStr,
    insert_mode: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) -> bool {
    if extend_sized_and_record(screen, viewport, target, &s, insert_mode, true) {
        return true;
    }
    if legacy_emoji_compatibility != EmojiPolicy::Combine && is_legacy_emoji_zero_width_control(&s)
    {
        screen.charset.single_shift = None;
        // Preserve selectors and joiners for copying, without widening the
        // preceding cell or joining the next pictograph to it.
        if legacy_emoji_compatibility == EmojiPolicy::Legacy
            && let Some((text, width)) = try_extend_prev_cell(screen, viewport, target, &s, false)
        {
            set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
            return true;
        }
        return false;
    }

    if legacy_emoji_compatibility == EmojiPolicy::Combine {
        let extension = if s == "\u{FE0F}" {
            Some(GraphemeExtension::EmojiPresentation)
        } else if is_single_regional_indicator(&s) {
            Some(GraphemeExtension::Flag)
        } else if is_single_emoji_modifier(&s) {
            Some(GraphemeExtension::EmojiModifier)
        } else {
            None
        };
        if let Some(extension) = extension
            && extend_grapheme(screen, viewport, target, &s, insert_mode, extension)
        {
            return true;
        }
    }

    if should_try_extend_prev_cell(&s)
        && let Some((combined, width)) = try_extend_prev_cell(
            screen,
            viewport,
            target,
            &s,
            legacy_emoji_compatibility != EmojiPolicy::Combine,
        )
    {
        trace!("Combining with previous cell to form {:?}", combined);
        set_target_last_char_after_in_place_extension(screen, viewport, target, combined, width);
        return true;
    }

    trace!("Not combining with previous cell");
    screen.charset.single_shift = None;

    let width_override = legacy_emoji_scalar_width_override(&s, legacy_emoji_compatibility);
    put_char_to_target(screen, viewport, target, s, insert_mode, width_override)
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
fn put_printable_impl(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    s: SmolStr,
    insert_mode: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) {
    let mut chars = s.chars();
    if let Some(ch) = chars.next()
        && chars.next().is_none()
        && let Some(mapped) = translated_codepoint(screen, ch)
    {
        put_charset_char(
            screen,
            viewport,
            target,
            mapped,
            insert_mode,
            legacy_emoji_compatibility,
        );
        return;
    }

    put_char_impl(
        screen,
        viewport,
        target,
        s,
        insert_mode,
        legacy_emoji_compatibility,
    );
}

#[inline(always)]
fn put_8bit_byte_impl(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    byte: u8,
    insert_mode: bool,
) {
    if byte == 0x7f {
        if let Some(text) =
            charset::translate_gl_del(&mut screen.charset, screen.nrc_mode, screen.upss)
        {
            screen.grapheme_continuation =
                put_char_to_target(screen, viewport, target, text, insert_mode, Some(1));
        }
        return;
    }

    let charset = screen.charset.gr_charset();
    if charset::gr_byte_is_ignored(byte, charset, screen.upss) {
        return;
    }
    screen.charset.single_shift = None;
    let ch = charset::translate_gr_byte(byte, charset, screen.nrc_mode, screen.upss)
        .unwrap_or_else(|| {
            let ch = char::from(byte);
            SmolStr::new_inline(ch.encode_utf8(&mut [0u8; 4]))
        });
    screen.grapheme_continuation = put_charset_char(
        screen,
        viewport,
        target,
        ch,
        insert_mode,
        EmojiPolicy::Combine,
    );
}

#[inline(always)]
fn put_text_run_impl(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    run: &str,
    insert_mode: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) {
    if run.is_empty() {
        return;
    }

    let mut chars = run.chars();
    let run = if screen.charset.single_shift.is_some() {
        let ch = chars.next().unwrap();
        put_printable_impl(
            screen,
            viewport,
            target,
            SmolStr::new_inline(ch.encode_utf8(&mut [0u8; 4])),
            insert_mode,
            legacy_emoji_compatibility,
        );
        chars.as_str()
    } else {
        run
    };
    if run.is_empty() {
        return;
    }

    let bytes = run.as_bytes();

    // Only the ASCII in a decoded text run can require charset translation.
    if charset::gl_charset_requires_translation(&screen.charset, screen.nrc_mode) {
        for ch in run.chars() {
            put_printable_impl(
                screen,
                viewport,
                target,
                SmolStr::new_inline(ch.encode_utf8(&mut [0u8; 4])),
                insert_mode,
                legacy_emoji_compatibility,
            );
        }
        return;
    }

    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i] >= 0x20 && bytes[i] <= 0x7E {
            i += 1;
        }
        if i > start {
            put_ascii_run_fast(screen, viewport, target, &bytes[start..i], insert_mode);
        }
        if i >= bytes.len() {
            break;
        }

        let len = utf8_char_len(bytes[i]);
        put_char_impl(
            screen,
            viewport,
            target,
            SmolStr::new_inline(&run[i..i + len]),
            insert_mode,
            legacy_emoji_compatibility,
        );
        i += len;
    }
}

#[inline(always)]
fn utf8_char_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

#[inline(always)]
fn put_char_to_target(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    s: SmolStr,
    insert_mode: bool,
    width_override: Option<usize>,
) -> bool {
    let natural_width = width_override.unwrap_or_else(|| font41::drcs_cell_text(&s).width());
    if natural_width == 0 {
        screen.charset.single_shift = None;
        return false;
    }
    let Some(width) = fit_char_to_target(screen, viewport, target, natural_width) else {
        return false;
    };

    let style = target_style(screen, target).unwrap();
    let col = target_cursor_col(screen, target).unwrap() as usize;
    if insert_mode {
        target_shift_chars(screen, viewport, target, col, width);
    }

    target_clear_anchored_cells(screen, viewport, target, col, col + width);
    let row = target_row_mut(screen, viewport, target).unwrap();
    write_styled_glyph(row, col, width, style, &s);
    let clipped_wide = row.len() == 1 && natural_width == 2;
    row.clipped_wide |= clipped_wide;
    set_target_last_char(
        screen,
        target,
        s,
        if clipped_wide { natural_width } else { width },
    );
    advance_target_cursor(screen, target, width as u32);
    true
}

#[inline(always)]
fn cell_anchor(
    cells: &[SmolStr],
    mut col: usize,
) -> usize {
    while col > 0 && cells[col].is_empty() {
        col -= 1;
    }
    col
}

fn cell_width_at(
    cells: &[SmolStr],
    anchor: usize,
) -> usize {
    1 + cells[anchor + 1..]
        .iter()
        .take_while(|cell| cell.is_empty())
        .count()
}

fn clear_overlapping_cells(
    row: &mut Row,
    start: usize,
    end: usize,
    style: CellStyle,
) {
    // The renderer uses the stored continuation cells. Text width can differ
    // from that span, for example after a change to mode 2027.
    let first = cell_anchor(&row.cells, start);
    let last = cell_anchor(&row.cells, end - 1);
    let last_end = last + cell_width_at(&row.cells, last);
    for range in [first..start, end..last_end] {
        if !range.is_empty() {
            row.clear_expanded_range(range, style.fg, style.fg_index, style.bg, style.bg_index);
        }
    }
}

#[inline(always)]
fn write_styled_glyph(
    row: &mut Row,
    col: usize,
    width: usize,
    style: CellStyle,
    s: &SmolStr,
) {
    if col == 0 {
        row.clipped_wide = false;
    }
    if row.wrap_end.is_some_and(|wrap_end| col + width > wrap_end) {
        row.wrap_end = None;
    }
    if row.has_wide_cells {
        clear_overlapping_cells(row, col, col + width, style);
    }
    row.cells[col] = s.clone();
    row.spaces[col..col + width].fill(CellSpace::Ordinary);
    row.spaces[col] = CellSpace::from_printed_space(s == " ");
    row.may_have_kitty_placeholder |= s.starts_with(crate::image::KITTY_UNICODE_PLACEHOLDER);
    if width > 1 {
        row.cells[col + 1..col + width].fill(continuation_cell());
        row.has_wide_cells = true;
    }

    fill_row_style(row, col, width, style);
}

#[inline(always)]
fn fill_row_style(
    row: &mut Row,
    col: usize,
    width: usize,
    style: CellStyle,
) {
    row.invalidate_kitty_placeholders();
    row.fg[col..col + width].fill(style.fg);
    row.fg_index[col..col + width].fill(style.fg_index);
    row.bg[col..col + width].fill(style.bg);
    row.bg_index[col..col + width].fill(style.bg_index);
    row.attrs[col..col + width].fill(style.attrs);
    row.underline_color[col..col + width].fill(style.underline_color);
    row.underline_index[col..col + width].fill(style.underline_index);
    row.links[col..col + width].fill(style.link);
}

fn cell_style(
    row: &Row,
    col: usize,
) -> CellStyle {
    CellStyle {
        fg: row.fg[col],
        fg_index: row.fg_index[col],
        bg: row.bg[col],
        bg_index: row.bg_index[col],
        attrs: row.attrs[col],
        underline_color: row.underline_color[col],
        underline_index: row.underline_index[col],
        link: row.links[col],
    }
}

#[inline(always)]
fn screen_style(screen: &Screen) -> CellStyle {
    CellStyle {
        fg: screen.pen.fg,
        fg_index: screen.pen.fg_index,
        bg: screen.pen.bg,
        bg_index: screen.pen.bg_index,
        attrs: screen.pen.attrs,
        underline_color: screen.pen.underline_color,
        underline_index: screen.pen.underline_index,
        link: screen.current_hyperlink,
    }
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

    screen.grid.track_selection_row(prev_row);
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

fn wrapped_predecessor(
    screen: &Screen,
    active_row: usize,
) -> Option<(usize, usize)> {
    let prev_row = active_row.checked_sub(1)?;
    if screen
        .page_memory
        .as_ref()
        .is_some_and(|page| prev_row < page.active_page_start())
    {
        return None;
    }
    let row = screen.grid.rows.get(prev_row)?;
    if !row.wrapped {
        return None;
    }
    let right = row.wrap_end.unwrap_or(row.cells.len()).min(row.cells.len());
    Some((prev_row, right.checked_sub(1)?))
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

fn early_wrap_end(
    screen: &Screen,
    viewport: &Viewport,
    cols: usize,
) -> Option<usize> {
    let col = screen.cursor.col as usize;
    (col < cols).then(|| {
        let row = screen::active_row_index(screen, viewport);
        // Keep printed cells after the cursor and exclude unused padding.
        col.max(screen.grid.rows[row].printed_len())
    })
}

fn soft_wrap(
    screen: &mut Screen,
    viewport: &Viewport,
    preserve_top_origin_scrollback: bool,
    wrap_end: Option<usize>,
) {
    let viewport = &screen::screen_viewport(screen, viewport);
    let (col, region) = soft_wrap_destination(screen, viewport, screen.cursor.col);
    screen.cursor.col = col;
    if !matches!(region, ScrollRegion::Rectangle { .. }) {
        let r = screen::active_row_index(screen, viewport);
        screen.grid.track_selection_row(r);
        let row = &mut screen.grid.rows[r];
        row.wrapped = true;
        row.wrap_end = wrap_end.or_else(|| {
            (row.line_attr != crate::screen::row::LineAttr::Normal)
                .then(|| row.line_attr.display_cols(viewport.cols) as usize)
        });
    }
    if screen.cursor.row == screen.scroll_bottom {
        scroll::scroll_up(screen, viewport, region, 1, preserve_top_origin_scrollback);
    } else if screen.cursor.row < viewport.rows - 1 {
        screen.cursor.row += 1;
    }
    // A double-width destination can end before the left margin.
    super::clamp_cursor_to_row_width(screen, viewport);
}

fn soft_wrap_destination(
    screen: &Screen,
    viewport: &Viewport,
    col: u32,
) -> (u32, ScrollRegion) {
    if uses_right_print_margin(screen, col) {
        (
            screen.left_margin,
            scroll::margin_scroll_region(screen, viewport),
        )
    } else {
        (0, scroll::full_width_scroll_region(screen, viewport))
    }
}

#[cfg(test)]
mod tests {
    use palette::Srgb;

    use super::super::test_support::*;
    use super::super::*;
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    #[ignore = "run with --release --ignored --nocapture to time full scrollback"]
    fn benchmark_recycled_ascii_rows() {
        use std::hint::black_box;

        use utils41::Instant;

        let input = b"0123456789 abcde".repeat(1024);
        for cols in [80, 160, 320] {
            let mut term = TestTerm::new(cols, 24, 1000, 16, 8);
            for _ in 0..24 {
                term.process(&input);
            }
            assert!(term.active.grid.total_popped > 0);
            let mut samples = [0.0; 7];
            for sample in &mut samples {
                let start = Instant::now();
                for _ in 0..512 {
                    term.process(black_box(&input));
                }
                *sample = 8.0 / start.elapsed().as_secs_f64();
                black_box(&term);
            }
            samples.sort_by(f64::total_cmp);
            eprintln!(
                "{cols} columns: {:.1} MiB/s median, {samples:.1?}",
                samples[3]
            );
        }
    }

    #[test]
    fn wrapped_ascii_replaces_recycled_cells_and_preserves_pending_wrap() {
        let mut term = TestTerm::new(6, 2, 1, 16, 8);
        term.process("\x1b#6\u{754c}\r\nsecond\r\nthird!".as_bytes());
        term.process(b"\x1b[1;31;44;58;5;12m\x1b]8;;https://example.com\x07");
        term.process(b" a bcZ");

        assert_eq!(term.active.grid.total_popped, 1);
        assert_eq!(term.cursor(), (1, 6));
        assert!(term.visible_row(0).wrapped);
        assert_eq!(term.row_text(1), " a bcZ");
        let row = term.visible_row(1);
        assert_eq!(row.line_attr, screen::row::LineAttr::Normal);
        assert!(!row.wrapped);
        assert!(!row.has_wide_cells);
        assert_eq!(row.spaces[0], CellSpace::Printed);
        assert_eq!(row.spaces[1], CellSpace::Ordinary);
        let style = screen_style(&term.active);
        assert!(style.link.is_some());
        assert_eq!(row.links, [style.link; 6]);
        assert_eq!(row.attrs, [style.attrs; 6]);
        assert_eq!(row.fg_index, [style.fg_index; 6]);
        assert_eq!(row.bg_index, [style.bg_index; 6]);
        assert_eq!(row.underline_index, [style.underline_index; 6]);

        term.process(b"\x1b[b");
        assert_eq!(term.row_text(1), "Z     ");
        assert_eq!(term.cursor(), (1, 1));
    }

    #[test]
    fn wrapped_ascii_trims_images_and_split_sized_text() {
        let mut term = TestTerm::new(4, 3, 0, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[3;1Hlast");
        let image = crate::test_support::place_test_image(&mut term, 2, 0, 16);
        term.process(b"next");
        assert_eq!(term.active.images[&image].row, 1);
        assert!(term.visible_row(0).sized_text().is_empty());
        assert_eq!(term.row_text(0), "    ");
        assert_eq!(term.row_text(1), "last");
        assert_eq!(term.row_text(2), "next");
    }

    #[test]
    fn repeated_wraps_on_a_single_row_preserve_the_last_break_and_blank_tail() {
        for chunk in [1, 4, 14] {
            let mut term = TestTerm::new(4, 1, 0, 16, 8);
            for bytes in b"abcdefghijklmn".chunks(chunk) {
                term.process(bytes);
            }
            assert_eq!(term.active.grid.total_popped, 3);
            assert!(term.active.grid.last_popped_wrapped);
            assert_eq!(term.row_text(0), "mn  ");
            assert_eq!(term.cursor(), (0, 2));
            assert!(!term.visible_row(0).wrapped);
        }
    }

    // -- put_char -----------------------------------------------------------

    #[test]
    fn put_char_writes_with_current_colors_and_advances() {
        let (mut screen, viewport) = setup();
        screen.pen.fg = Srgb::new(1, 2, 3);
        screen.pen.bg = Srgb::new(4, 5, 6);

        put_char(&mut screen, &viewport, SmolStr::new_inline("A"), false);

        let r = screen.grid.active_row_index(&screen.cursor, &viewport);
        assert_eq!(screen.grid.rows[r].cells[0], "A");
        assert_eq!(screen.grid.rows[r].fg[0], Srgb::new(1, 2, 3));
        assert_eq!(screen.grid.rows[r].bg[0], Srgb::new(4, 5, 6));
        assert_eq!(screen.cursor.col, 1);
        assert_eq!(screen.cursor.row, 0);
    }

    #[test]
    fn put_char_soft_wraps_at_right_edge() {
        let mut term = setup_term();
        term.process(b"abcdefghij");

        // Cursor sits past the right edge; the next char should wrap.
        assert_eq!(term.cursor_col(), TEST_COLS);
        term.process(b"k");

        assert_eq!(term.cursor_row(), 1);
        assert_eq!(term.cursor_col(), 1);
        assert!(term.visible_row(0).wrapped);
        assert_eq!(&term.row_text(1)[..1], "k");
    }

    #[test]
    fn a_wide_write_right_of_the_margin_wraps_at_full_width() {
        for row in [2, 3] {
            let mut term = TestTerm::new(8, 3, 10, 16, 8);
            term.process(b"0aaaaaa0\r\n1bbbbbb1\r\n2cccccc2\x1b[?69h\x1b[3;7s");
            term.process(format!("\x1b[{row};8H\u{754c}").as_bytes());

            assert_eq!(term.cursor(), (2, 2));
            assert_eq!(&term.visible_row(2).cells()[..2], &["\u{754c}", ""]);
            if row == 2 {
                assert_eq!(term.row_text(0), "0aaaaaa0");
                assert_eq!(term.row_text(1), "1bbbbbb1");
                assert_eq!(
                    &term.visible_row(2).cells()[2..],
                    &["c", "c", "c", "c", "c", "2"]
                );
            } else {
                assert_eq!(term.row_text(0), "1bbbbbb1");
                assert_eq!(term.row_text(1), "2cccccc2");
                assert_eq!(&term.visible_row(2).cells()[2..], &[" "; 6]);
            }
            assert!(term.visible_row(1).wrapped);
        }
    }

    #[test]
    fn wrapping_to_a_double_width_row_clamps_the_left_margin() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            for split in 0..=3 {
                let mut term = setup_term();
                term.process(mode);
                term.process(b"\x1b[2;1H\x1b#6\x1b[?69h\x1b[6;10s\x1b[1;10H");
                term.process(&b"ABC"[..split]);
                term.process(&b"ABC"[split..]);

                assert_eq!(term.visible_row(0).cells()[9], "A");
                assert_eq!(term.visible_row(1).cells()[4], "B");
                assert_eq!(term.visible_row(2).cells()[5], "C");
                assert_eq!(term.cursor(), (2, 6));
            }
        }
    }

    #[test]
    fn color_and_bell_preserve_pending_wrap() {
        let mut term = setup_term();
        term.process(b"abcdefghij");
        term.process(b"\x1b[31m\x07k");

        assert_eq!(term.cursor_row(), 1);
        assert_eq!(&term.row_text(1)[..1], "k");
        assert_eq!(&term.row_text(0)[9..10], "j");
    }

    #[test]
    fn ascii_insert_mode_batches_stop_at_the_left_margin() {
        for chunks in [&[b"XY".as_slice()][..], &[b"X".as_slice(), b"Y"][..]] {
            let mut term = setup_term();
            term.process(b"abcdefghij\x1b[?69h\x1b[3;6s\x1b[1;2H\x1b[4h");
            for chunk in chunks {
                term.process(chunk);
            }
            assert_eq!(term.row_text(0), "aXYbcdfghi");
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn insert_mode_grapheme_growth_uses_the_anchors_margin() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = setup_term();
            term.process(mode);
            term.process(b"abcdefghij\x1b[?69h\x1b[3;6s\x1b[1;2H\x1b[4h");
            term.process("\u{2764}".as_bytes());
            term.process("\u{fe0f}".as_bytes());

            assert_eq!(
                term.visible_row(0).cells(),
                &[
                    "a",
                    "\u{2764}\u{fe0f}",
                    "",
                    "b",
                    "c",
                    "d",
                    "e",
                    "f",
                    "g",
                    "h"
                ]
            );
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn put_char_folds_combining_mark_into_previous_cell() {
        let mut term = setup_term();
        // U+0301 COMBINING ACUTE ACCENT - feeding "e" then the combining mark
        // should store the full grapheme "é" in one cell without advancing.
        term.process("e\u{0301}".as_bytes());

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "e\u{0301}");
        assert_eq!(term.cursor_col(), 1);
    }

    #[test]
    fn combining_mark_distinguishes_printed_and_erased_spaces() {
        for (prefix, expected) in [
            (" ", " \u{0301}"),
            (" \x1b[1G\x1b[X\x1b[2G", " "),
            ("\x1b[2G", " "),
        ] {
            let mut term = setup_term();
            term.process(format!("{prefix}\u{0301}X").as_bytes());

            assert_eq!(&term.visible_row(0).cells()[..2], &[expected, "X"]);
            assert_eq!(term.cursor(), (0, 2));
        }
    }

    #[test]
    fn combining_mark_after_addressing_outside_the_margin_does_not_wrap() {
        let mut term = setup_term();
        term.process("\x1b[?69h\x1b[3;6s\x1b[6GA\x1b[7G\u{0301}\x1b[6nX".as_bytes());

        assert_eq!(term.take_pending_output(), b"\x1b[1;7R");
        assert_eq!(&term.visible_row(0).cells()[5..7], &["A\u{0301}", "X"]);
        assert_eq!(term.cursor(), (0, 7));
    }

    #[test]
    fn repeat_after_combining_at_a_pending_margin_wraps_the_complete_cell() {
        for mode in ["", "\x1b[?2027h"] {
            let mut term = setup_term();
            term.process(format!("{mode}\x1b[?69h\x1b[3;6s\x1b[6GA\u{0301}\x1b[b").as_bytes());

            assert_eq!(term.visible_row(0).cells()[5], "A\u{0301}");
            assert_eq!(term.visible_row(1).cells()[2], "A\u{0301}");
            assert_eq!(term.cursor(), (1, 3));
        }
    }

    #[test]
    fn raw_latin1_soft_hyphen_consumes_single_shift() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = setup_term();
            term.process(mode);
            term.process(b"\x1b%@\x1b-A\x1b~\x1b*0\x1bN\xadq");

            assert_eq!(&term.visible_row(0).cells()[..2], &["\u{00ad}", "q"]);
            assert_eq!(term.cursor(), (0, 2));
        }
    }

    #[test]
    fn grapheme_mode_combines_after_unchanged_dec_graphics_translation() {
        let mut term = setup_term();
        term.process(b"\x1b[?2027h\x1b(0A");
        term.process("\u{0301}".as_bytes());
        term.process(b"\x1b[bq");

        assert_eq!(
            &term.visible_row(0).cells()[..3],
            &["A\u{0301}", "A\u{0301}", "\u{2500}"]
        );
        assert_eq!(term.cursor_col(), 3);
    }

    #[test]
    fn grapheme_mode_combines_after_raw_graphics() {
        for input in [b"\x1b.A\x1bN\x7f".as_slice(), b"\x1b-A\x1b~\xff"] {
            let mut term = setup_term();
            term.process(b"\x1b[?2027h");
            term.process(input);
            term.process("\u{0301}".as_bytes());
            term.process(b"\x1b[b");

            assert_eq!(&term.visible_row(0).cells()[..2], &["\u{ff}\u{0301}"; 2]);
            assert_eq!(term.cursor_col(), 2);
        }
    }

    #[test]
    fn grapheme_mode_combines_after_translated_dec_graphics() {
        let mut term = setup_term();
        term.process(b"\x1b[?2027h\x1b(0q");
        term.process("\u{0301}".as_bytes());
        term.process(b"\x1b[bq");

        assert_eq!(
            &term.visible_row(0).cells()[..3],
            &["\u{2500}\u{0301}", "\u{2500}\u{0301}", "\u{2500}"]
        );
        assert_eq!(term.cursor_col(), 3);
    }

    #[test]
    fn repeat_respects_the_cell_byte_limit_after_sized_text() {
        for mode in ["", "\x1b[?2027h"] {
            for (base, copies) in [("\u{e9}", 2), ("\u{1e01}", 0)] {
                let marks = "\u{301}".repeat((MAX_CELL_TEXT_BYTES - 2) / 2);
                let text = format!("{base}{marks}");
                let mut term = setup_term();
                term.process(format!("{mode}\x1b]66;s=2;{text}\x07").as_bytes());
                let col = term.cursor_col();
                assert_eq!(col, 2);
                term.process(b"\x1b[2b");
                assert_eq!(term.cursor_col(), col + copies);
                for i in 0..copies {
                    assert_eq!(term.visible_row(0).cells()[(col + i) as usize], text);
                }
            }
        }
    }

    #[test]
    fn oversized_repeat_consumes_pending_single_shift_in_legacy_mode() {
        let mut term = setup_term();
        let marks = "\u{301}".repeat(MAX_CELL_TEXT_BYTES / 2);
        term.process(format!("\x1b]66;s=2;a{marks}\x07").as_bytes());
        term.process(b"\x1b*0\x1bN\x1b[2bq");
        assert_eq!(term.visible_row(0).cells()[2], "q");
    }

    #[test]
    fn repeat_keeps_legacy_regional_indicators_in_separate_cells() {
        let mut term = setup_term();
        term.emoji_compatibility_mode = config41::EmojiCompatibilityMode::On;
        term.process("\u{1f1fa}\x1b[2bX".as_bytes());

        assert_eq!(
            &term.visible_row(0).cells()[..4],
            &["\u{1f1fa}", "\u{1f1fa}", "\u{1f1fa}", "X"]
        );
        assert_eq!(term.cursor(), (0, 4));
    }

    #[test]
    fn combining_mark_without_an_allocated_predecessor_is_ignored() {
        let mut term = setup_term();
        term.process(b"old\x1b]133;A\x07\x1b[2;4r\x1b[?6h\t");
        let cursor = term.cursor();
        term.process("\u{0301}".as_bytes());
        assert_eq!(term.cursor(), cursor);
        term.process(b"X");
        assert_eq!(term.visible_row(cursor.0).cells()[cursor.1 as usize], "X");
    }

    #[test]
    fn widening_restores_clipped_flags_and_keycaps() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            for cluster in ["\u{1f1fa}\u{1f1f8}", "1\u{fe0f}\u{20e3}"] {
                let mut term = TestTerm::new(1, 3, 10, 16, 8);
                term.process(mode);
                term.process(cluster.as_bytes());
                assert_eq!(term.cursor(), (0, 1));
                assert_eq!(term.visible_row(0).cells()[0], cluster);

                term.inner.resize(4, 3);
                assert_eq!(term.cursor(), (0, 2));
                term.process(b"X");
                assert_eq!(term.visible_row(0).cells(), &[cluster, "", "X", " "]);
            }
        }
    }

    #[test]
    fn put_text_run_writes_narrow_utf8_scalars() {
        let mut term = setup_term();
        term.process("éøλ".as_bytes());

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "é");
        assert_eq!(row.cells[1].as_str(), "ø");
        assert_eq!(row.cells[2].as_str(), "λ");
        assert_eq!(term.cursor_col(), 3);
    }

    // -- wide (2-column) glyph handling ------------------------------------

    #[test]
    fn put_char_wide_glyph_occupies_two_cells_and_advances_cursor() {
        let mut term = setup_term();
        term.process("好".as_bytes());

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "好");
        assert_eq!(row.cells[1].as_str(), ""); // continuation
        assert_eq!(term.cursor_col(), 2);
    }

    #[test]
    fn put_char_wide_glyph_soft_wraps_when_it_would_overhang() {
        let mut term = setup_term();
        // Fill 9 of 10 columns with narrow chars so only 1 column is free.
        term.process(b"abcdefghi");
        assert_eq!(term.cursor_col(), 9);

        term.process("好".as_bytes());

        // The wide glyph didn't fit at col 9, so we soft-wrap and place it
        // on the next row.
        assert_eq!(term.cursor_row(), 1);
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "好");
        assert_eq!(row.cells[1].as_str(), "");
        assert_eq!(term.cursor_col(), 2);
        assert!(term.visible_row(0).wrapped);
    }

    #[test]
    fn wide_glyph_recovers_its_width_after_wrapping_from_a_double_width_row() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = TestTerm::new(2, 3, 10, 16, 8);
            term.process(mode);
            term.process(b"\x1b#6A");
            term.process("\u{597d}".as_bytes());

            assert!(term.visible_row(0).wrapped);
            assert_eq!(term.visible_row(1).cells(), &["\u{597d}", ""]);
            assert_eq!(term.cursor(), (1, 2));
        }
    }

    #[test]
    fn put_char_narrow_overwriting_wide_anchor_blanks_continuation() {
        let mut term = setup_term();
        term.process("好b".as_bytes());
        // Move cursor back to col 0 and stomp on the anchor with a narrow char.
        term.process(b"\x1b[1;1H");
        term.process(b"x");

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "x");
        // The continuation at col 1 is now orphaned - must be blanked.
        assert_eq!(row.cells[1].as_str(), " ");
        assert_eq!(row.cells[2].as_str(), "b");
    }

    #[test]
    fn put_char_narrow_overwriting_wide_continuation_blanks_anchor() {
        let mut term = setup_term();
        term.process("好b".as_bytes());
        // Park cursor on the continuation (col 1) and write a narrow char.
        term.process(b"\x1b[1;2H");
        term.process(b"x");

        let row = term.visible_row(term.cursor_row());
        // The anchor at col 0 is now orphaned - must be blanked.
        assert_eq!(row.cells[0].as_str(), " ");
        assert_eq!(row.cells[1].as_str(), "x");
        assert_eq!(row.cells[2].as_str(), "b");
    }

    #[test]
    fn put_char_wide_overwriting_wide_blanks_both_neighbours() {
        let mut term = setup_term();
        // [好, "", 世, "", a]
        term.process("好世a".as_bytes());
        // Park on col 1 (好's continuation) and write a new wide glyph that
        // straddles the old layout.
        term.process(b"\x1b[1;2H");
        term.process("界".as_bytes());

        let row = term.visible_row(term.cursor_row());
        // 好's anchor (col 0) is orphaned - blanked.
        assert_eq!(row.cells[0].as_str(), " ");
        // New wide glyph at cols 1-2.
        assert_eq!(row.cells[1].as_str(), "界");
        assert_eq!(row.cells[2].as_str(), "");
        // 世's orphaned continuation (at col 3) is blanked.
        assert_eq!(row.cells[3].as_str(), " ");
        assert_eq!(row.cells[4].as_str(), "a");
    }

    #[test]
    fn put_char_zwj_emoji_merges_into_previous_wide_cell() {
        let mut term = setup_term();
        // 👩‍💻 = 👩 ZWJ 💻. Once the ZWJ has folded into the previous cell,
        // the following emoji should also extend that same grapheme cluster
        // instead of starting a fresh wide glyph cell of its own.
        term.process("👩\u{200D}💻".as_bytes());

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "👩\u{200D}💻");
        assert_eq!(row.cells[1].as_str(), "");
        assert_eq!(row.cells[2].as_str(), " ");
        assert_eq!(term.cursor_col(), 2);
    }

    #[test]
    fn put_char_zwj_text_default_emoji_merges_into_previous_wide_cell() {
        let mut term = setup_term();
        term.process("👩\u{200D}♀\u{FE0F}".as_bytes());

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "👩\u{200D}♀\u{FE0F}");
        assert_eq!(row.cells[1].as_str(), "");
        assert_eq!(term.cursor_col(), 2);
    }

    #[test]
    fn put_char_emoji_modifier_merges_into_previous_wide_cell() {
        let mut term = setup_term();
        term.process("👍🏽".as_bytes());

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "👍🏽");
        assert_eq!(row.cells[1].as_str(), "");
        assert_eq!(term.cursor_col(), 2);
    }

    #[test]
    fn put_char_emoji_modifier_widens_a_text_presentation_base() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = setup_term();
            term.process(mode);
            term.process("\u{261d}".as_bytes());
            assert_eq!(term.cursor_col(), 1);
            term.process("\u{1f3fd}X".as_bytes());

            let row = term.visible_row(0);
            assert_eq!(&row.cells()[..3], &["\u{261d}\u{1f3fd}", "", "X"]);
            assert_eq!(term.cursor_col(), 3);
        }
    }

    #[test]
    fn put_char_write_after_zwj_emoji_preserves_full_cluster() {
        let mut term = setup_term();
        term.process("👩\u{200D}💻".as_bytes());
        term.process(b"X");

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "👩\u{200D}💻");
        assert_eq!(row.cells[1].as_str(), "");
        assert_eq!(row.cells[2].as_str(), "X");
        assert_eq!(term.cursor_col(), 3);
    }
}

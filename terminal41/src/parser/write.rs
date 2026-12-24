use font41::attrs::CellAttrs;
use icu_properties::CodePointMapData;
use icu_properties::props::BinaryProperty;
use icu_properties::props::EmojiModifier;
use icu_properties::props::EmojiModifierBase;
use icu_properties::props::EmojiPresentation;
use icu_properties::props::ExtendedPictographic;
use icu_properties::props::GraphemeClusterBreak;
use icu_properties::props::RegionalIndicator;
use smol_str::SmolStr;
use smol_str::SmolStrBuilder;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;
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
use crate::screen::PrintedCell;
use crate::screen::StatusLine;
use crate::screen::grid;
use crate::screen::row::CellSpace;
use crate::screen::row::blank_cell;
use crate::screen::row::continuation_cell;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;

mod sized;
use sized::extend_sized_predecessor;
pub(crate) use sized::put_sized_text;

#[derive(Clone, Copy)]
enum WriteTarget {
    Main {
        preserve_top_origin_scrollback: bool,
    },
    Status,
}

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

pub(super) fn status_line_mut(screen: &mut Screen) -> Option<&mut StatusLine> {
    screen::status_line_writable(screen)
        .then_some(screen.status_line.as_mut())
        .flatten()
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
pub(crate) fn put_ascii_run_with_scrollback_policy(
    screen: &mut Screen,
    viewport: &Viewport,
    run: &[u8],
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
) {
    put_ascii_run_impl(
        screen,
        viewport,
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        },
        run,
        insert_mode,
    );
}

pub(crate) fn put_status_ascii_run(
    screen: &mut Screen,
    viewport: &Viewport,
    run: &[u8],
    insert_mode: bool,
) {
    put_ascii_run_impl(screen, viewport, WriteTarget::Status, run, insert_mode);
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
pub(crate) fn put_printable_with_scrollback_policy_and_emoji_compat(
    screen: &mut Screen,
    viewport: &Viewport,
    s: SmolStr,
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) {
    put_printable_impl(
        screen,
        viewport,
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        },
        s,
        insert_mode,
        legacy_emoji_compatibility,
    );
}

fn status_emoji_policy(emoji: EmojiPolicy) -> EmojiPolicy {
    // Shell command editing only applies to the main display.
    match emoji {
        EmojiPolicy::Shell => EmojiPolicy::Combine,
        other => other,
    }
}

pub(crate) fn put_status_printable(
    screen: &mut Screen,
    viewport: &Viewport,
    s: SmolStr,
    insert_mode: bool,
    emoji: EmojiPolicy,
) {
    put_printable_impl(
        screen,
        viewport,
        WriteTarget::Status,
        s,
        insert_mode,
        status_emoji_policy(emoji),
    );
}

#[inline(always)]
pub(crate) fn put_8bit_byte_with_scrollback_policy(
    screen: &mut Screen,
    viewport: &Viewport,
    byte: u8,
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
) {
    put_8bit_byte_impl(
        screen,
        viewport,
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        },
        byte,
        insert_mode,
    );
}

pub(crate) fn put_status_8bit_byte(
    screen: &mut Screen,
    viewport: &Viewport,
    byte: u8,
    insert_mode: bool,
) {
    put_8bit_byte_impl(screen, viewport, WriteTarget::Status, byte, insert_mode);
}

#[inline(always)]
pub(crate) fn put_text_run_with_scrollback_policy_and_emoji_compat(
    screen: &mut Screen,
    viewport: &Viewport,
    run: &str,
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
    legacy_emoji_compatibility: EmojiPolicy,
) {
    put_text_run_impl(
        screen,
        viewport,
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        },
        run,
        insert_mode,
        legacy_emoji_compatibility,
    );
}

pub(crate) fn put_status_text_run(
    screen: &mut Screen,
    viewport: &Viewport,
    run: &str,
    insert_mode: bool,
    emoji: EmojiPolicy,
) {
    put_text_run_impl(
        screen,
        viewport,
        WriteTarget::Status,
        run,
        insert_mode,
        status_emoji_policy(emoji),
    );
}

pub(crate) fn put_grapheme_text(
    screen: &mut Screen,
    viewport: &Viewport,
    mut text: &str,
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
    mut widths: Option<&mut font41::GraphemeWidths>,
) {
    let target = if screen.active_display == screen::ActiveDisplay::Status
        && screen::status_line_writable(screen)
    {
        WriteTarget::Status
    } else {
        WriteTarget::Main {
            preserve_top_origin_scrollback,
        }
    };

    while let Some(ch) = text.chars().next() {
        let ascii_can_batch = ch.is_ascii()
            && screen.charset.single_shift.is_none()
            && !charset::gl_charset_requires_translation(&screen.charset, screen.nrc_mode)
            && (!screen.grapheme_continuation
                || target_last_char(screen, target).is_some_and(|last| last.text.is_ascii()));
        if ascii_can_batch {
            let len = text.as_bytes().iter().take_while(|b| b.is_ascii()).count();
            put_ascii_run_fast(
                screen,
                viewport,
                target,
                &text.as_bytes()[..len],
                insert_mode,
            );
            screen.grapheme_continuation = true;
            text = &text[len..];
            continue;
        }

        let scalar = &text[..ch.len_utf8()];
        text = &text[ch.len_utf8()..];
        // GL designations still apply to ASCII. UTF-8 scalars are already
        // decoded, so GR mappings apply only on the 8-bit write path.
        let mapped = if ch.is_ascii() {
            translated_codepoint(screen, ch)
        } else {
            // A single shift applies to one character. Do not carry it over
            // to the next ASCII character if this scalar cannot use it.
            screen.charset.single_shift = None;
            None
        };
        if let Some(mapped) = mapped.filter(|mapped| mapped.as_str() != scalar) {
            put_char_to_target(screen, viewport, target, mapped, insert_mode, Some(1));
            screen.grapheme_continuation = true;
        } else if screen.grapheme_continuation
            && let Some((text, width)) =
                extend_sized_predecessor(screen, viewport, target, scalar, insert_mode)
        {
            set_target_last_char(screen, target, text, width);
            screen.grapheme_continuation = true;
        } else if !screen.grapheme_continuation
            || !extend_grapheme(
                screen,
                viewport,
                target,
                scalar,
                insert_mode,
                GraphemeExtension::Unicode(widths.as_deref_mut()),
            )
        {
            let attrs = target_style(screen, target).unwrap().attrs;
            let mut width = grapheme_width(scalar, attrs, widths.as_deref_mut());
            if width == 0
                && CodePointMapData::<GraphemeClusterBreak>::new().get(ch)
                    == GraphemeClusterBreak::Prepend
            {
                // A prepend mark needs an anchor until its base arrives.
                width = 1;
            }
            screen.grapheme_continuation = width > 0;
            put_char_to_target(
                screen,
                viewport,
                target,
                SmolStr::new_inline(scalar),
                insert_mode,
                Some(width),
            );
        }
    }
}

fn grapheme_width(
    text: &str,
    attrs: CellAttrs,
    widths: Option<&mut font41::GraphemeWidths>,
) -> usize {
    crate::grapheme_columns(text, || widths.map_or(1, |w| w.columns(text, attrs)))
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
    let mut builder = SmolStrBuilder::new();
    builder.push_str(&row.cells[col]);
    builder.push_str(scalar);
    let combined = builder.finish();
    if combined.graphemes(true).nth(1).is_some() || font41::drcs_cell_text(&combined) != combined {
        return false;
    }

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
    let cursor_col = target_cursor_col(screen, target);
    if let Some((text, width)) = extend_sized_predecessor(screen, viewport, target, &s, insert_mode)
    {
        if target_cursor_col(screen, target) == cursor_col {
            set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
        } else {
            set_target_last_char(screen, target, text, width);
        }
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
fn put_ascii_run_fast(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    run: &[u8],
    insert_mode: bool,
) {
    debug_assert_printable_ascii_run(run);
    let Some(style) = target_style(screen, target) else {
        return;
    };
    let mut i = 0;
    while i < run.len() {
        if run.len() - i >= viewport.cols as usize
            && matches!(target, WriteTarget::Main { .. })
            && !insert_mode
            && write_recycled_ascii_row(screen, viewport, &run[i..], style)
        {
            i += viewport.cols as usize;
            set_target_last_char(screen, target, ascii_cell(run[i - 1]), 1);
            continue;
        }
        if !prepare_ascii_cursor(screen, viewport, target) {
            // Skipping a lower slice can move the cursor past a blocked byte.
            i += 1;
            continue;
        }

        let cols = target_cols(screen, viewport, target).unwrap() as usize;
        let col = target_cursor_col(screen, target).unwrap() as usize;
        let remaining_cols = match target {
            WriteTarget::Main { .. } => {
                let row = screen::active_row_index(screen, viewport);
                // In insert mode the shift ends at the right margin only
                // when the starting column is inside the margins.
                let left = screen.left_margin as usize;
                let limit = if insert_mode && col < left {
                    cols.min(left)
                } else {
                    cols
                };
                screen.grid.rows[row]
                    .sized_text
                    .iter()
                    .filter(|slice| slice.row_offset != 0 && slice.col > col)
                    .map(|slice| slice.col)
                    .min()
                    .unwrap_or(limit)
                    .min(limit)
                    - col
            }
            WriteTarget::Status => cols - col,
        };
        let chunk_len = (run.len() - i).min(remaining_cols);

        if insert_mode {
            target_shift_chars(screen, viewport, target, col, chunk_len);
        }

        target_clear_anchored_cells(screen, viewport, target, col, col + chunk_len);
        write_ascii_chunk(
            target_row_mut(screen, viewport, target).unwrap(),
            col,
            &run[i..i + chunk_len],
            style,
        );
        advance_target_cursor(screen, target, chunk_len as u32);
        i += chunk_len;
        set_target_last_char(screen, target, ascii_cell(run[i - 1]), 1);
    }
}

pub(crate) fn paced_ascii_chunk_len(
    screen: &Screen,
    viewport: &Viewport,
    len: usize,
) -> usize {
    if screen::status_line_selected(screen) || screen.cursor.row > screen.scroll_bottom {
        return len;
    }
    let viewport = screen::screen_viewport(screen, viewport);
    let row = screen::active_row_index(screen, &viewport);
    if screen
        .grid
        .rows
        .get(row)
        .is_some_and(|row| !row.sized_text.is_empty())
    {
        // Reserved cells in lower slices can force an early wrap.
        return 1;
    }
    if !screen.autowrap {
        return len;
    }
    if screen.charset.single_shift.is_some()
        || charset::gl_charset_requires_translation(&screen.charset, screen.nrc_mode)
        || (screen.grapheme_continuation
            && screen
                .last_char
                .as_ref()
                .is_some_and(|last| !last.text.is_ascii()))
    {
        return 1;
    }
    let remaining = main_print_cols(screen, &viewport).saturating_sub(screen.cursor.col);
    // At a pending wrap, write just the byte that triggers the scroll.
    len.min(remaining.max(1) as usize)
}

/// A full row written immediately after a bottom-edge wrap can replace the
/// evicted row in one pass. Selection tracking needs the intermediate blank.
fn write_recycled_ascii_row(
    screen: &mut Screen,
    viewport: &Viewport,
    run: &[u8],
    style: CellStyle,
) -> bool {
    if screen.cursor.col != viewport.cols
        || !screen.autowrap
        || screen.cursor.row != screen.scroll_bottom
        || !matches!(
            scroll::margin_scroll_region(screen, viewport),
            ScrollRegion::Viewport
        )
        || screen.page_memory.is_some()
        || screen.grid.selection_edit.is_some()
        || !screen.grid.can_recycle_row(viewport)
        || screen.grid.rows[0].len() != viewport.cols
    {
        return false;
    }

    let grid = &mut screen.grid;
    let bottom = grid.rows.len() - 1;
    let previous = &mut grid.rows[bottom];
    if previous.line_attr != screen::row::LineAttr::Normal {
        return false;
    }
    previous.wrapped = true;
    previous.wrap_end = None;
    let mut row = grid.pop_front_row().expect("full grid has a front row");
    row.reset_for_overwrite();
    let width = viewport.cols as usize;
    write_ascii_chunk(&mut row, 0, &run[..width], style);
    grid.rows.push_back(row);
    screen.images.trim_front(1);
    screen.images.clear_written_cells(bottom, 0, width);
    screen.scroll_generation = screen.scroll_generation.wrapping_add(1);
    true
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
fn write_ascii_chunk(
    row: &mut Row,
    col: usize,
    chunk: &[u8],
    style: CellStyle,
) {
    let end = col + chunk.len();
    if col == 0 {
        row.clipped_wide = false;
    }
    if row.wrap_end.is_some_and(|wrap_end| end > wrap_end) {
        row.wrap_end = None;
    }

    if row.has_wide_cells {
        clear_overlapping_cells(row, col, end, style);
    }

    for (cell, &b) in row.cells[col..col + chunk.len()].iter_mut().zip(chunk) {
        *cell = ascii_cell(b);
    }
    for (space, &byte) in row.spaces[col..end].iter_mut().zip(chunk) {
        *space = crate::screen::row::CellSpace::from_printed_space(byte == b' ');
    }
    fill_row_style(row, col, chunk.len(), style);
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
fn should_try_extend_prev_cell(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return true;
    }

    is_grapheme_extension_candidate(ch)
}

#[inline(always)]
fn is_grapheme_extension_candidate(ch: char) -> bool {
    ch.width() == Some(0)
        || is_emoji_modifier(ch)
        || is_extended_pictographic(ch)
        || is_regional_indicator(ch)
}

fn is_single_regional_indicator(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(is_regional_indicator) && chars.next().is_none()
}

#[inline(always)]
fn is_regional_indicator(ch: char) -> bool {
    RegionalIndicator::for_char(ch)
}

#[inline(always)]
fn is_extended_pictographic(ch: char) -> bool {
    ExtendedPictographic::for_char(ch)
}

#[inline(always)]
fn debug_assert_printable_ascii_run(run: &[u8]) {
    debug_assert!(
        run.iter().all(|&b| (0x20..=0x7E).contains(&b)),
        "put_ascii_run_fast requires printable ASCII bytes"
    );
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
    row.spaces[col..col + width].fill(crate::screen::row::CellSpace::Ordinary);
    row.spaces[col] = crate::screen::row::CellSpace::from_printed_space(s == " ");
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
fn status_style(status: &StatusLine) -> CellStyle {
    CellStyle {
        fg: status.pen.fg,
        fg_index: status.pen.fg_index,
        bg: status.pen.bg,
        bg_index: status.pen.bg_index,
        attrs: status.pen.attrs,
        underline_color: status.pen.underline_color,
        underline_index: status.pen.underline_index,
        link: status.current_hyperlink,
    }
}

#[inline(always)]
fn status_line_ref(screen: &Screen) -> Option<&StatusLine> {
    screen::status_line_writable(screen)
        .then_some(screen.status_line.as_ref())
        .flatten()
}

#[inline(always)]
fn target_style(
    screen: &Screen,
    target: WriteTarget,
) -> Option<CellStyle> {
    match target {
        WriteTarget::Main { .. } => Some(screen_style(screen)),
        WriteTarget::Status => status_line_ref(screen).map(status_style),
    }
}

#[inline(always)]
fn target_cols(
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

fn print_cols_at(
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

fn uses_right_print_margin(
    screen: &Screen,
    col: u32,
) -> bool {
    // A print at the margin leaves the cursor one column past it.
    // Cursor addressing can reach the same column, but clears the last print.
    col <= screen.right_margin
        || (col == screen.right_margin.saturating_add(1) && screen.last_char.is_some())
}

#[inline(always)]
fn target_cursor_col(
    screen: &Screen,
    target: WriteTarget,
) -> Option<u32> {
    match target {
        WriteTarget::Main { .. } => Some(screen.cursor.col),
        WriteTarget::Status => status_line_ref(screen).map(|status| status.cursor.col),
    }
}

#[inline(always)]
fn set_target_last_char(
    screen: &mut Screen,
    target: WriteTarget,
    last: SmolStr,
    width: usize,
) {
    let cell = PrintedCell { text: last, width };
    match target {
        WriteTarget::Main { .. } => screen.last_char = Some(cell),
        WriteTarget::Status => {
            if let Some(status) = status_line_mut(screen) {
                status.last_char = Some(cell);
            }
        }
    }
}

fn set_target_last_char_after_in_place_extension(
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

fn target_last_char(
    screen: &Screen,
    target: WriteTarget,
) -> Option<&PrintedCell> {
    match target {
        WriteTarget::Main { .. } => screen.last_char.as_ref(),
        WriteTarget::Status => status_line_ref(screen)?.last_char.as_ref(),
    }
}

#[inline(always)]
fn prepare_ascii_cursor(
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
            if status.cursor.col >= cols {
                status.cursor.col = cols - 1;
            }
            true
        }
    }
}

#[inline(always)]
fn fit_char_to_target(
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
                    let width = natural_width.min(
                        main_print_cols(screen, viewport).saturating_sub(screen.cursor.col)
                            as usize,
                    );
                    return sized::skip_lower_slices(
                        screen,
                        viewport,
                        width,
                        preserve_top_origin_scrollback,
                    );
                } else {
                    screen.cursor.col = cols.saturating_sub(width as u32);
                }
            }
            sized::skip_lower_slices(screen, viewport, width, preserve_top_origin_scrollback)
        }
        WriteTarget::Status => {
            let status = status_line_mut(screen)?;
            let cols = status.row.len().max(1);
            let width = natural_width.min(cols as usize);
            if status.cursor.col + width as u32 > cols {
                status.cursor.col = cols.saturating_sub(width as u32);
            }
            Some(width)
        }
    }
}

#[inline(always)]
fn target_shift_chars(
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

fn insert_end_col(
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
fn target_clear_anchored_cells(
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
    grid::sized::erase_intersecting(&mut screen.grid, row, left_col..right_col, false);
    screen.images.clear_written_cells(row, left_col, right_col);
}

#[inline(always)]
fn target_row_mut<'a>(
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
fn advance_target_cursor(
    screen: &mut Screen,
    target: WriteTarget,
    num_graphemes: u32,
) {
    match target {
        WriteTarget::Main { .. } => {
            screen.cursor.col += num_graphemes;
        }
        WriteTarget::Status => {
            if let Some(status) = status_line_mut(screen) {
                status.cursor.col += num_graphemes;
            }
        }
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
    if prev_row != active_row {
        screen.grid.combined_predecessor_row = Some(screen.grid.total_popped + prev_row);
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
    if font41::drcs_cell_text(prev) != prev.as_str() {
        return None;
    }

    let mut combined = SmolStrBuilder::new();
    combined.push_str(prev);
    combined.push_str(s);
    let combined = combined.finish();

    if combined.graphemes(true).count() > 1 || font41::drcs_cell_text(&combined) != combined {
        trace!(
            "Combined string {:?} is not a single grapheme, cannot combine",
            combined
        );
        return None;
    }

    if legacy_emoji_compatibility && is_legacy_emoji_cluster(&combined) {
        trace!("Legacy emoji compatibility blocks combining {:?}", combined);
        return None;
    }

    row.invalidate_kitty_placeholders();
    row.cells[col] = combined.clone();
    Some((combined, cell_width_at(&row.cells, col)))
}

fn can_extend_cell(
    row: &Row,
    col: usize,
) -> bool {
    let text = &row.cells[col];
    !text.is_empty() && (text != " " || row.spaces[col] == CellSpace::Printed)
}

const MAX_CELL_TEXT_BYTES: usize = 128;

fn is_legacy_emoji_cluster(s: &str) -> bool {
    s.chars().any(|ch| {
        is_zero_width_emoji_control(ch)
            || is_emoji_modifier(ch)
            || is_emoji_modifier_base(ch)
            || is_emoji_presentation_scalar(ch)
    })
}

fn is_legacy_emoji_zero_width_control(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    chars.next().is_none() && is_zero_width_emoji_control(ch)
}

fn legacy_emoji_scalar_width_override(
    s: &str,
    policy: EmojiPolicy,
) -> Option<usize> {
    (is_single_emoji_modifier(s)
        || (policy == EmojiPolicy::Legacy && is_single_regional_indicator(s)))
    .then_some(2)
}

fn is_single_emoji_modifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(is_emoji_modifier) && chars.next().is_none()
}

fn is_zero_width_emoji_control(ch: char) -> bool {
    matches!(ch, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}')
}

fn is_emoji_modifier(ch: char) -> bool {
    EmojiModifier::for_char(ch)
}

fn is_emoji_modifier_base(ch: char) -> bool {
    EmojiModifierBase::for_char(ch)
}

fn is_emoji_presentation_scalar(ch: char) -> bool {
    EmojiPresentation::for_char(ch)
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

use icu_properties::CodePointMapData;
use icu_properties::props::GraphemeClusterBreak;
use smol_str::SmolStr;
use unicode_width::UnicodeWidthStr;

use crate::Screen;
use crate::Viewport;
use crate::apply::EmojiPolicy;
use crate::charset;
use crate::parser::ascii_cell;

mod ascii;
mod cell;
mod extend;
mod grapheme;
mod sized;
mod sized_predecessor;
mod target;
mod wrap;
use ascii::debug_assert_printable_ascii_run;
pub(crate) use ascii::paced_ascii_chunk_len;
use ascii::put_ascii_run_fast;
use cell::write_styled_glyph;
use extend::ExtensionMode;
use extend::ExtensionResult;
use extend::extend_previous_cell;
use grapheme::MAX_CELL_TEXT_BYTES;
use grapheme::grapheme_width;
use grapheme::is_legacy_emoji_zero_width_control;
use grapheme::is_zero_width_emoji_control;
use grapheme::legacy_emoji_scalar_width_override;
pub(crate) use sized::put_sized_text;
pub(crate) use target::WriteContext;
use target::WriteTarget;
use target::advance_target_cursor;
use target::fit_char_to_target;
use target::set_target_last_char;
use target::status_emoji_policy;
use target::target_clear_anchored_cells;
use target::target_cursor_col;
use target::target_last_char;
use target::target_row_mut;
use target::target_shift_chars;
use target::target_style;

#[derive(Clone, Copy)]
struct CellStyle {
    pen: crate::color::PenState,
    link: Option<crate::screen::hyperlink::HyperlinkId>,
}

impl CellStyle {
    #[inline]
    fn from_pen(
        pen: crate::color::PenState,
        link: Option<crate::screen::hyperlink::HyperlinkId>,
    ) -> Self {
        Self { pen, link }
    }

    #[inline]
    fn meta(self) -> crate::CellMeta {
        crate::CellMeta::from_pen(self.pen, self.link)
    }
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
    match extend_previous_cell(
        screen,
        viewport,
        target,
        &s,
        insert_mode,
        ExtensionMode::Terminal(legacy_emoji_compatibility),
    ) {
        ExtensionResult::Extended => return true,
        ExtensionResult::Ignored => return false,
        ExtensionResult::Unchanged => {}
    }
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

fn put_grapheme_text(
    screen: &mut Screen,
    mut text: &str,
    context: WriteContext,
    mut widths: Option<&mut font41::GraphemeWidths>,
) {
    let WriteContext {
        viewport,
        target,
        insert_mode,
        ..
    } = context;
    let viewport = &viewport;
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
            && extend_previous_cell(
                screen,
                viewport,
                target,
                scalar,
                insert_mode,
                ExtensionMode::Unicode(widths.as_deref_mut()),
            ) == ExtensionResult::Extended
        {
            screen.grapheme_continuation = true;
        } else {
            let attrs = target_style(screen, target).unwrap().pen.attrs;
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

#[cfg(test)]
mod tests {
    use palette::Srgb;

    use super::super::test_support::*;
    use super::super::*;
    use super::cell::screen_style;
    use super::*;
    use crate::screen::row::CellSpace;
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
        assert_eq!(row.meta[0].space(), CellSpace::Printed);
        assert_eq!(row.meta[1].space(), CellSpace::Ordinary);
        let style = screen_style(&term.active);
        assert!(style.link.is_some());
        assert_eq!(
            row.meta.iter().map(|cell| cell.link).collect::<Vec<_>>(),
            [style.link; 6]
        );
        assert_eq!(
            row.meta.iter().map(|cell| cell.attrs).collect::<Vec<_>>(),
            [style.pen.attrs; 6]
        );
        assert_eq!(
            row.meta
                .iter()
                .map(|cell| cell.fg_index())
                .collect::<Vec<_>>(),
            [style.pen.fg_index; 6]
        );
        assert_eq!(
            row.meta
                .iter()
                .map(|cell| cell.bg_index())
                .collect::<Vec<_>>(),
            [style.pen.bg_index; 6]
        );
        assert_eq!(
            row.meta
                .iter()
                .map(|cell| cell.underline_index())
                .collect::<Vec<_>>(),
            [style.pen.underline_index; 6]
        );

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
        assert_eq!(screen.grid.rows[r].meta[0].fg, Srgb::new(1, 2, 3));
        assert_eq!(screen.grid.rows[r].meta[0].bg, Srgb::new(4, 5, 6));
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

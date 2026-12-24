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

use super::GraphemeExtension;
use super::WriteContext;
use super::extend_grapheme;
use super::extend_sized_and_record;
use super::put_ascii_run_fast;
use super::put_char_to_target;
use super::target_last_char;
use super::target_style;
use super::translated_codepoint;
use crate::Row;
use crate::Screen;
use crate::apply::EmojiPolicy;
use crate::charset;
use crate::screen::row::CellSpace;

pub(super) const MAX_CELL_TEXT_BYTES: usize = 128;

pub(super) fn put_grapheme_text(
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
            && (extend_sized_and_record(screen, viewport, target, scalar, insert_mode, false)
                || extend_grapheme(
                    screen,
                    viewport,
                    target,
                    scalar,
                    insert_mode,
                    GraphemeExtension::Unicode(widths.as_deref_mut()),
                ))
        {
            screen.grapheme_continuation = true;
        } else {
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

pub(super) fn grapheme_width(
    text: &str,
    attrs: CellAttrs,
    widths: Option<&mut font41::GraphemeWidths>,
) -> usize {
    crate::grapheme_columns(text, || widths.map_or(1, |w| w.columns(text, attrs)))
}

pub(super) fn try_combine_cell_text(
    previous: &str,
    suffix: &str,
) -> Option<SmolStr> {
    if font41::drcs_cell_text(previous) != previous {
        return None;
    }
    let mut builder = SmolStrBuilder::new();
    builder.push_str(previous);
    builder.push_str(suffix);
    let combined = builder.finish();
    (combined.graphemes(true).nth(1).is_none() && font41::drcs_cell_text(&combined) == combined)
        .then_some(combined)
}

pub(super) fn can_extend_cell(
    row: &Row,
    col: usize,
) -> bool {
    let text = &row.cells[col];
    !text.is_empty() && (text != " " || row.meta[col].space() == CellSpace::Printed)
}

#[inline(always)]
pub(super) fn should_try_extend_prev_cell(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    chars.next().is_some() || is_grapheme_extension_candidate(ch)
}

#[inline(always)]
pub(super) fn is_grapheme_extension_candidate(ch: char) -> bool {
    ch.width() == Some(0)
        || is_emoji_modifier(ch)
        || ExtendedPictographic::for_char(ch)
        || is_regional_indicator(ch)
}

pub(super) fn is_single_regional_indicator(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(is_regional_indicator) && chars.next().is_none()
}

#[inline(always)]
pub(super) fn is_regional_indicator(ch: char) -> bool {
    RegionalIndicator::for_char(ch)
}

pub(super) fn is_legacy_emoji_cluster(text: &str) -> bool {
    text.chars().any(|ch| {
        is_zero_width_emoji_control(ch)
            || is_emoji_modifier(ch)
            || is_emoji_modifier_base(ch)
            || EmojiPresentation::for_char(ch)
    })
}

pub(super) fn is_legacy_emoji_zero_width_control(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    chars.next().is_none() && is_zero_width_emoji_control(ch)
}

pub(super) fn legacy_emoji_scalar_width_override(
    text: &str,
    policy: EmojiPolicy,
) -> Option<usize> {
    (is_single_emoji_modifier(text)
        || (policy == EmojiPolicy::Legacy && is_single_regional_indicator(text)))
    .then_some(2)
}

pub(super) fn is_single_emoji_modifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(is_emoji_modifier) && chars.next().is_none()
}

pub(super) fn is_zero_width_emoji_control(ch: char) -> bool {
    matches!(ch, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}')
}

pub(super) fn is_emoji_modifier(ch: char) -> bool {
    EmojiModifier::for_char(ch)
}

pub(super) fn is_emoji_modifier_base(ch: char) -> bool {
    EmojiModifierBase::for_char(ch)
}

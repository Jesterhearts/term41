use font41::attrs::CellAttrs;
use icu_properties::props::BinaryProperty;
use icu_properties::props::EmojiModifier;
use icu_properties::props::EmojiModifierBase;
use icu_properties::props::EmojiPresentation;
use icu_properties::props::ExtendedPictographic;
use icu_properties::props::RegionalIndicator;
use smol_str::SmolStr;
use smol_str::SmolStrBuilder;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use crate::Row;
use crate::apply::EmojiPolicy;
use crate::screen::row::CellSpace;

pub(super) const MAX_CELL_TEXT_BYTES: usize = 128;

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
    combine_graphemes(previous, suffix)
        .filter(|combined| font41::drcs_cell_text(combined) == combined)
}

pub(super) fn combine_graphemes(
    previous: &str,
    suffix: &str,
) -> Option<SmolStr> {
    let mut builder = SmolStrBuilder::new();
    builder.push_str(previous);
    builder.push_str(suffix);
    let combined = builder.finish();
    combined
        .graphemes(true)
        .nth(1)
        .is_none()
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

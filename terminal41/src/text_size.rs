use std::ops::Range;

use icu_properties::CodePointMapData;
use icu_properties::EmojiSetData;
use icu_properties::props::BasicEmoji;
use icu_properties::props::BinaryProperty;
use icu_properties::props::EastAsianWidth;
use icu_properties::props::EmojiModifier;
use icu_properties::props::EmojiModifierBase;
use icu_properties::props::GeneralCategory;
use icu_properties::props::GraphemeClusterBreak;
use icu_properties::props::RegionalIndicator;
pub(crate) use sized_text41::MAX_TEXT_BYTES;
pub use sized_text41::TextSize;
use smol_str::SmolStr;
use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

/// The part of a kitty text block that occupies one grid row. Slices carry
/// the text so a row can be rendered even when its anchor is off screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSlice {
    pub col: usize,
    pub width: usize,
    pub row_offset: u8,
    pub size: TextSize,
    pub text: SmolStr,
    // Byte offset in text. Extending the final grapheme preserves its start.
    pub(crate) last_grapheme_start: u16,
    // Only an OSC 66 block written without an explicit width can grow.
    pub(crate) natural_width: bool,
}

impl TextSlice {
    pub(crate) fn at(
        slices: &[Self],
        col: usize,
    ) -> Option<&Self> {
        let end = slices.partition_point(|slice| slice.col <= col);
        slices
            .get(end.checked_sub(1)?)
            .filter(|slice| slice.columns().contains(&col))
    }

    pub fn columns(&self) -> Range<usize> {
        self.col..self.col + self.width
    }

    pub(crate) fn intersects(
        &self,
        columns: &Range<usize>,
    ) -> bool {
        columns.start < columns.end
            && self.col < columns.end
            && self.col + self.width > columns.start
    }
}

/// Deterministic terminal grid columns for one grapheme under Mode 2027.
/// East Asian Ambiguous characters always occupy one column, independent of
/// font glyph advances.
pub fn terminal_grapheme_columns(text: &str) -> usize {
    // Image tiles, box drawing, and block elements must tile in adjacent cells.
    if crate::image::is_kitty_unicode_placeholder_cell(text)
        || matches!(text.chars().next(), Some('\u{2500}'..='\u{259F}'))
    {
        return 1;
    }
    text.width().min(2)
}

/// UI chrome columns for one grapheme where the caller owns both layout and
/// rendering. Terminal PTY cell placement must use `terminal_grapheme_columns`
/// so grid widths stay independent of font metrics.
pub fn chrome_grapheme_columns(
    text: &str,
    ambiguous: impl FnOnce() -> usize,
) -> usize {
    // Image tiles, box drawing and block elements must tile in adjacent cells.
    if crate::image::is_kitty_unicode_placeholder_cell(text)
        || matches!(text.chars().next(), Some('\u{2500}'..='\u{259F}'))
    {
        return 1;
    }
    let width = text.width().min(2);
    // The CJK width rules still treat some ambiguous letters as narrow.
    if width == 1
        && !text.is_ascii()
        && (text.width_cjk() > 1
            || text.chars().any(|ch| {
                CodePointMapData::<EastAsianWidth>::new().get(ch) == EastAsianWidth::Ambiguous
                    && ch.width() == Some(1)
            }))
    {
        return ambiguous();
    }
    width
}

/// Natural width of one grapheme under the kitty text sizing rules.
pub fn sized_grapheme_width(cluster: &str) -> usize {
    let mut chars = cluster.char_indices();
    let Some((mut previous_offset, mut previous)) = chars.next() else {
        return 0;
    };
    let emoji = EmojiSetData::new::<BasicEmoji>();
    let mut width = scalar_width(previous, emoji);
    for (offset, ch) in chars {
        match ch {
            '\u{0e33}' | '\u{0eb3}' if width == 1 => width = 2,
            '\u{fe0e}' if width == 2 && emoji.contains(previous) => width = 1,
            '\u{fe0f}'
                if width == 1
                    && emoji.contains_str(&cluster[previous_offset..offset + ch.len_utf8()]) =>
            {
                width = 2;
            }
            _ if width == 0
                && CodePointMapData::<GraphemeClusterBreak>::new().get(previous)
                    == GraphemeClusterBreak::Prepend =>
            {
                width = scalar_width(ch, emoji);
            }
            _ => {}
        }
        previous = ch;
        previous_offset = offset;
    }
    width
}

fn scalar_width(
    ch: char,
    emoji: icu_properties::EmojiSetDataBorrowed<'_>,
) -> usize {
    if ch.is_ascii() {
        return usize::from(!ch.is_ascii_control());
    }
    // Combining marks and emoji modifiers can be East Asian wide without
    // occupying cells.
    if EmojiModifier::for_char(ch)
        || matches!(
            CodePointMapData::<GeneralCategory>::new().get(ch),
            GeneralCategory::NonspacingMark
                | GeneralCategory::SpacingMark
                | GeneralCategory::EnclosingMark
                | GeneralCategory::Format
                | GeneralCategory::Control
        )
    {
        return 0;
    }
    let east_asian = CodePointMapData::<EastAsianWidth>::new().get(ch);
    if RegionalIndicator::for_char(ch)
        || matches!(east_asian, EastAsianWidth::Wide | EastAsianWidth::Fullwidth)
        || emoji.contains(ch)
        || EmojiModifierBase::for_char(ch)
    {
        return 2;
    }
    1
}

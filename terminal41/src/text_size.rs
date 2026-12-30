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
pub(crate) use osc41::sized_text::MAX_TEXT_BYTES;
pub use osc41::sized_text::TextSize;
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

/// Deterministic column-width policy for East Asian Ambiguous characters under
/// Mode 2027. Box-drawing (`U+2500..=U+259F`), block elements, and Kitty
/// Unicode placeholders always occupy one column regardless of this policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AmbiguousWidth {
    /// Treat East Asian Ambiguous graphemes as 1 column wide.
    #[default]
    Narrow,
    /// Treat East Asian Ambiguous graphemes as 2 columns wide.
    Wide,
}

fn visible_base_after_prepend(text: &str) -> &str {
    let break_map = CodePointMapData::<GraphemeClusterBreak>::new();
    let offset = text
        .char_indices()
        .find(|&(_, ch)| break_map.get(ch) != GraphemeClusterBreak::Prepend)
        .map_or(text.len(), |(idx, _)| idx);
    &text[offset..]
}

fn is_single_column_tiled_symbol(text: &str) -> bool {
    let base = visible_base_after_prepend(text);
    // Image tiles, box drawing, and block elements must tile in adjacent cells.
    crate::screen::placement::is_kitty_unicode_placeholder_cell(base)
        || matches!(base.chars().next(), Some('\u{2500}'..='\u{259F}'))
}

fn has_east_asian_ambiguous(text: &str) -> bool {
    !text.is_ascii()
        && text.chars().any(|ch| {
            CodePointMapData::<EastAsianWidth>::new().get(ch) == EastAsianWidth::Ambiguous
                && ch.width() == Some(1)
        })
}

fn is_chrome_ambiguous(text: &str) -> bool {
    !text.is_ascii() && (text.width_cjk() > 1 || has_east_asian_ambiguous(text))
}

/// Deterministic terminal grid columns for one grapheme under Mode 2027.
/// East Asian Ambiguous characters always occupy one column, independent of
/// font glyph advances.
pub fn terminal_grapheme_columns(text: &str) -> usize {
    terminal_grapheme_columns_with_policy(text, AmbiguousWidth::Narrow)
}

/// Deterministic terminal grid columns for one grapheme under Mode 2027 using
/// an explicit East Asian Ambiguous width policy.
pub fn terminal_grapheme_columns_with_policy(
    text: &str,
    ambiguous: AmbiguousWidth,
) -> usize {
    if is_single_column_tiled_symbol(text) {
        return 1;
    }
    if !text.is_empty() && visible_base_after_prepend(text).is_empty() {
        // Reserve a single provisional column for prepend-only graphemes until
        // a visible base arrives, matching terminal placement and keeping
        // tiled symbols after multiple prepend marks 1 column wide.
        return 1;
    }
    let width = text.width().min(2);
    if width == 1 && ambiguous == AmbiguousWidth::Wide && has_east_asian_ambiguous(text) {
        return 2;
    }
    width
}

/// UI chrome columns for one grapheme where the caller owns both layout and
/// rendering. Terminal PTY cell placement must use `terminal_grapheme_columns`
/// so grid widths stay independent of font metrics.
pub fn chrome_grapheme_columns(
    text: &str,
    ambiguous: impl FnOnce() -> usize,
) -> usize {
    if is_single_column_tiled_symbol(text) {
        return 1;
    }
    let width = text.width().min(2);
    // The CJK width rules still treat some ambiguous letters as narrow.
    if width == 1 && is_chrome_ambiguous(text) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_width_policy_is_deterministic_and_keeps_tiled_symbols_narrow() {
        for sym in ["\u{2193}", "\u{25CF}", "\u{00B7}", "\u{2026}", "\u{00D7}"] {
            assert_eq!(
                terminal_grapheme_columns_with_policy(sym, AmbiguousWidth::Narrow),
                1,
                "narrow policy for {sym:?}"
            );
            assert_eq!(
                terminal_grapheme_columns_with_policy(sym, AmbiguousWidth::Wide),
                2,
                "wide policy for {sym:?}"
            );
        }

        // Box-drawing, block elements, and Kitty placeholders stay width 1
        // under both policies (even after a Unicode prepend mark) so tiled
        // borders and images remain aligned.
        for tiled in [
            "─",
            "│",
            "╭",
            "▀",
            "█",
            "░",
            "\u{10EEEE}\u{0305}",
            "\u{0605}\u{2500}",
            "\u{0600}\u{0600}\u{2500}",
            "\u{0605}\u{10EEEE}",
        ] {
            assert_eq!(
                terminal_grapheme_columns_with_policy(tiled, AmbiguousWidth::Narrow),
                1
            );
            assert_eq!(
                terminal_grapheme_columns_with_policy(tiled, AmbiguousWidth::Wide),
                1
            );
        }
        for prepend_only in ["\u{0605}", "\u{0600}", "\u{0600}\u{0600}"] {
            assert_eq!(
                terminal_grapheme_columns_with_policy(prepend_only, AmbiguousWidth::Narrow),
                1
            );
            assert_eq!(
                terminal_grapheme_columns_with_policy(prepend_only, AmbiguousWidth::Wide),
                1
            );
        }

        // East Asian Neutral symbols stay width 1 under the Wide policy even if
        // legacy CJK heuristics treat them as wide.
        for neutral in ["\u{2155}", "\u{24EA}"] {
            assert_eq!(
                terminal_grapheme_columns_with_policy(neutral, AmbiguousWidth::Narrow),
                1,
                "narrow policy for neutral {neutral:?}"
            );
            assert_eq!(
                terminal_grapheme_columns_with_policy(neutral, AmbiguousWidth::Wide),
                1,
                "wide policy for neutral {neutral:?}"
            );
        }

        // ASCII stays narrow and East Asian Wide stays wide under both.
        assert_eq!(
            terminal_grapheme_columns_with_policy("a", AmbiguousWidth::Wide),
            1
        );
        assert_eq!(
            terminal_grapheme_columns_with_policy("好", AmbiguousWidth::Narrow),
            2
        );
        assert_eq!(
            terminal_grapheme_columns_with_policy("好", AmbiguousWidth::Wide),
            2
        );
    }
}

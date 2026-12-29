use icu_properties::props::BinaryProperty;
use icu_properties::props::EmojiPresentation;

use crate::FontId;
use crate::attrs::CellAttrs;

/// The set of weight/style variants loaded for one user-requested family.
/// `regular` is always present -- if the regular weight/style can't be found,
/// the family is dropped from the list outright. The other three variants
/// are optional; a missing variant means the renderer falls back to the
/// closest available face and synthesizes the missing style when possible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FamilyVariants {
    pub(crate) regular: FontId,
    pub(crate) bold: Option<FontId>,
    pub(crate) italic: Option<FontId>,
    pub(crate) bold_italic: Option<FontId>,
}

/// Pick the face that should shape a cell with the given attributes, walking
/// `families` in user-declared order. Returns `(font_id, synth_bold,
/// synth_italic)` -- synth flags are set when the chosen face doesn't natively
/// cover the requested style and the renderer should fake it on top.
///
/// Degradation prefers preserving the rarer style: for BOLD|ITALIC with only
/// a bold face available, keep bold and synthesize italic via vertex shear;
/// with only an italic face, keep italic and synthesize bold (COLR only).
pub(crate) fn pick_variant(
    families: &[FamilyVariants],
    want_bold: bool,
    want_italic: bool,
) -> (FontId, bool, bool) {
    let final_fallback = FamilyVariants {
        regular: FontId::EmbeddedFallback,
        bold: None,
        italic: None,
        bold_italic: None,
    };
    let family = families.first().unwrap_or(&final_fallback);
    let exact = match (want_bold, want_italic) {
        (false, false) => Some(family.regular),
        (true, false) => family.bold,
        (false, true) => family.italic,
        (true, true) => family.bold_italic,
    };
    if let Some(idx) = exact {
        return (idx, false, false);
    }
    match (want_bold, want_italic) {
        (true, true) => {
            if let Some(idx) = family.bold {
                return (idx, false, true);
            }
            if let Some(idx) = family.italic {
                return (idx, true, false);
            }
            (family.regular, true, true)
        }
        (true, false) => (family.regular, true, false),
        (false, true) => (family.regular, false, true),
        (false, false) => (family.regular, false, false),
    }
}

pub(crate) fn preferred_font_for_cell(
    families: &[FamilyVariants],
    attrs: CellAttrs,
    wants_color: bool,
    private_use: bool,
    nerd_symbol_font_id: Option<FontId>,
) -> Option<FontId> {
    if wants_color {
        return None;
    }

    if private_use && let Some(font_id) = nerd_symbol_font_id {
        return Some(font_id);
    }

    let (font_id, _, _) = pick_variant(
        families,
        attrs.contains(CellAttrs::BOLD),
        attrs.contains(CellAttrs::ITALIC),
    );
    Some(font_id)
}

pub(crate) fn cluster_has_private_use(cell: &str) -> bool {
    cell.chars().any(is_private_use_codepoint)
}

pub(crate) fn is_private_use_codepoint(ch: char) -> bool {
    let cp = ch as u32;
    matches!(cp, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
}

/// True when a cluster is likely meant to render as a colour emoji. Covers the
/// two common routes: explicit `VS16` selector and default emoji presentation.
pub(crate) fn cluster_prefers_color(cell: &str) -> bool {
    match cell
        .chars()
        .rev()
        .find(|ch| matches!(ch, '\u{FE0E}' | '\u{FE0F}'))
    {
        Some('\u{FE0E}') => false,
        Some('\u{FE0F}') => true,
        _ => cell.chars().any(has_default_emoji_presentation),
    }
}

pub(crate) fn has_default_emoji_presentation(c: char) -> bool {
    EmojiPresentation::for_char(c)
}

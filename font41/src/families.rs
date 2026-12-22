#[cfg(feature = "system-fonts")]
use std::collections::HashSet;
#[cfg(feature = "system-fonts")]
use std::sync::Arc;

use icu_properties::props::BinaryProperty;
use icu_properties::props::EmojiPresentation;
#[cfg(feature = "system-fonts")]
use log::debug;
#[cfg(feature = "system-fonts")]
use log::info;

use crate::attrs::CellAttrs;
#[cfg(feature = "system-fonts")]
use crate::charmap::charmap_lookup;
#[cfg(feature = "system-fonts")]
use crate::color_tables::color_table_score;
#[cfg(feature = "system-fonts")]
use crate::loader;
#[cfg(feature = "system-fonts")]
use crate::loader::LazyFontFace;

#[cfg(feature = "system-fonts")]
pub(crate) const NERD_SYMBOL_FAMILY: &str = "nerd font";
#[cfg(feature = "system-fonts")]
pub(crate) const NERD_SYMBOL_FAMILY_MONO: &str = "nerd font mono";
#[cfg(feature = "system-fonts")]
const NERD_SYMBOL_SAMPLE: &[char] = &[
    '\u{e0a0}',  // Powerline branch.
    '\u{e0b0}',  // Powerline separator.
    '\u{e200}',  // Font Awesome Extension.
    '\u{e300}',  // Weather icons.
    '\u{e5fa}',  // Seti UI + custom icons.
    '\u{e700}',  // Devicons.
    '\u{f000}',  // Font Awesome.
    '\u{f400}',  // Octicons.
    '\u{f0001}', // Material Design Icons.
];

/// The set of weight/style variants loaded for one user-requested family.
/// `regular` is always present -- if the regular weight/style can't be found,
/// the family is dropped from the list outright. The other three variants
/// are optional; a missing variant means the renderer falls back to the
/// closest available face and synthesizes the missing style when possible.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FamilyVariants {
    pub(crate) regular: usize,
    pub(crate) bold: Option<usize>,
    pub(crate) italic: Option<usize>,
    pub(crate) bold_italic: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
#[cfg(feature = "system-fonts")]
pub(crate) struct VariantStyle {
    pub(crate) is_bold: bool,
    pub(crate) is_italic: bool,
}

/// Look up a face in `db` that matches `family` with *exactly* the requested
/// weight and style. fontdb's `query()` will fuzzy-match (a BOLD query falls
/// back to a NORMAL face when no bold is available); we reject those fuzzy
/// hits so a missing variant stays missing and the caller can record it as
/// `None` in the family table.
#[cfg(feature = "system-fonts")]
pub(crate) fn load_family_variant(
    db: &fontdb::Database,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    loaded_face_ids: &mut HashSet<fontdb::ID>,
    family: &fontdb::Family<'_>,
    weight: fontdb::Weight,
    style: fontdb::Style,
    variant_style: VariantStyle,
) -> Option<usize> {
    if let fontdb::Family::Name(name) = family {
        let (id, font_face) = pick_named_family_face(db, name, weight, style, variant_style)?;
        let idx = fonts.len();
        fonts.push(font_face);
        loaded_face_ids.insert(id);
        return Some(idx);
    }

    let query = fontdb::Query {
        families: std::slice::from_ref(family),
        weight,
        stretch: fontdb::Stretch::Normal,
        style,
    };
    let id = db.query(&query)?;
    let face = db.face(id)?;
    if face.weight != weight || face.style != style {
        return None;
    }
    let is_color_hint = db.with_face_data(id, color_table_score).unwrap_or_default() > 0;
    let is_nerd_symbol_hint = nerd_symbol_family_priority(face).is_some();
    let font_face = loader::lazy_font_face(
        db,
        id,
        is_color_hint,
        is_nerd_symbol_hint,
        variant_style.is_bold,
        variant_style.is_italic,
    )?;
    let idx = fonts.len();
    fonts.push(font_face);
    loaded_face_ids.insert(id);
    Some(idx)
}

#[cfg(feature = "system-fonts")]
pub(crate) fn append_nerd_symbol_fallback(
    db: &fontdb::Database,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    loaded_face_ids: &mut HashSet<fontdb::ID>,
) {
    if fonts.iter().any(|font| font.is_nerd_symbol_hint) {
        return;
    }
    let Some((id, family_name)) = pick_nerd_symbol_face(db, loaded_face_ids) else {
        return;
    };
    let is_color_hint = db.with_face_data(id, color_table_score).unwrap_or_default() > 0;
    let Some(font_face) = loader::lazy_font_face(db, id, is_color_hint, true, false, false) else {
        return;
    };

    fonts.push(font_face);
    loaded_face_ids.insert(id);
    info!("loaded Nerd Font symbol fallback: {family_name}");
}

#[cfg(feature = "system-fonts")]
fn pick_nerd_symbol_face(
    db: &fontdb::Database,
    loaded_face_ids: &HashSet<fontdb::ID>,
) -> Option<(fontdb::ID, String)> {
    let mut candidates: Vec<_> = db
        .faces()
        .filter(|face| !loaded_face_ids.contains(&face.id))
        .filter_map(|face| {
            let (name, priority) = nerd_symbol_family(face)?;
            let regular_style = face.weight == fontdb::Weight::NORMAL
                && face.style == fontdb::Style::Normal
                && face.stretch == fontdb::Stretch::Normal;
            Some((name, priority, regular_style, face))
        })
        .collect();
    candidates.sort_by_key(|&(_, _, regular, face)| (!regular, !face.monospaced));

    // Try another style only if the preferred face has no usable symbols.
    let mut scored = HashSet::new();
    candidates
        .into_iter()
        .filter_map(|(name, priority, regular, face)| {
            let key = name.to_lowercase();
            if scored.contains(&key) {
                return None;
            }
            let glyph_score = db.with_face_data(face.id, nerd_symbol_coverage_score)?;
            if glyph_score == 0 {
                return None;
            }
            scored.insert(key);
            debug!("Nerd Font symbol fallback candidate: {name} (score={glyph_score})");
            let rank = (glyph_score, priority, regular, face.monospaced);
            Some((rank, face.id, name))
        })
        .max_by_key(|(rank, _, _)| *rank)
        .map(|(_, id, name)| (id, name.to_owned()))
}

#[cfg(feature = "system-fonts")]
pub(crate) fn nerd_symbol_family_priority(face: &fontdb::FaceInfo) -> Option<u8> {
    nerd_symbol_family(face).map(|(_, priority)| priority)
}

#[cfg(feature = "system-fonts")]
fn nerd_symbol_family(face: &fontdb::FaceInfo) -> Option<(&str, u8)> {
    face.families
        .iter()
        .filter_map(|(name, _)| {
            let normalized = name.to_lowercase();
            if normalized.contains(NERD_SYMBOL_FAMILY_MONO) {
                Some((name.as_str(), 2))
            } else if normalized.contains(NERD_SYMBOL_FAMILY) {
                Some((name.as_str(), 1))
            } else {
                None
            }
        })
        .max_by_key(|&(_, priority)| priority)
}

#[cfg(feature = "system-fonts")]
fn nerd_symbol_coverage_score(
    data: &[u8],
    face_index: u32,
) -> u8 {
    let Ok(font) = read_fonts::FontRef::from_index(data, face_index) else {
        return 0;
    };
    NERD_SYMBOL_SAMPLE
        .iter()
        .filter(|&&ch| charmap_lookup(&font, ch) != 0)
        .count()
        .try_into()
        .unwrap_or(u8::MAX)
}

#[cfg(feature = "system-fonts")]
fn pick_named_family_face(
    db: &fontdb::Database,
    name: &str,
    weight: fontdb::Weight,
    style: fontdb::Style,
    variant_style: VariantStyle,
) -> Option<(fontdb::ID, Arc<LazyFontFace>)> {
    let mut candidates: Vec<_> = db
        .faces()
        .filter(|face| {
            face.weight == weight
                && face.style == style
                && face.stretch == fontdb::Stretch::Normal
                && face.families.iter().any(|family| family.0 == name)
        })
        .filter_map(|face| {
            let score = db.with_face_data(face.id, loader::eligible_font_color_score)??;
            Some((face, score))
        })
        .collect();

    // Try the highest color score first, keeping the last face on equal
    // scores. Only load now if another eligible face could take its place.
    let has_alternative = candidates.len() > 1;
    candidates.sort_by_key(|&(_, score)| score);
    candidates.into_iter().rev().find_map(|(face, score)| {
        let is_nerd_symbol_hint = nerd_symbol_family_priority(face).is_some();
        let font = loader::lazy_font_face(
            db,
            face.id,
            score > 0,
            is_nerd_symbol_hint,
            variant_style.is_bold,
            variant_style.is_italic,
        )?;
        if has_alternative {
            font.load()?;
        }
        Some((face.id, font))
    })
}

/// Pick the face that should shape a cell with the given attributes, walking
/// `families` in user-declared order. Returns `(font_index, synth_bold,
/// synth_italic)` -- synth flags are set when the chosen face doesn't natively
/// cover the requested style and the renderer should fake it on top.
///
/// Degradation prefers preserving the rarer style: for BOLD|ITALIC with only
/// a bold face available, keep bold and synthesize italic via vertex shear;
/// with only an italic face, keep italic and synthesize bold (COLR only).
pub(crate) fn pick_variant(
    families: &[FamilyVariants],
    final_fallback: usize,
    want_bold: bool,
    want_italic: bool,
) -> (usize, bool, bool) {
    let final_fallback = FamilyVariants {
        regular: final_fallback,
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
    final_font_index: usize,
    attrs: CellAttrs,
    wants_color: bool,
    private_use: bool,
    nerd_symbol_font_index: Option<usize>,
) -> Option<usize> {
    if wants_color {
        return None;
    }

    if private_use && let Some(font_index) = nerd_symbol_font_index {
        return Some(font_index);
    }

    let (font_index, _, _) = pick_variant(
        families,
        final_font_index,
        attrs.contains(CellAttrs::BOLD),
        attrs.contains(CellAttrs::ITALIC),
    );
    Some(font_index)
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

fn has_default_emoji_presentation(c: char) -> bool {
    EmojiPresentation::for_char(c)
}

#[cfg(feature = "system-fonts")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixture_face;

    fn cff_without_color(name: &str) -> fontdb::FaceInfo {
        let mut data = include_bytes!("../resources/fonts/mixed-cff-svg-test.otf").to_vec();
        // Rename the SVG table so the fixture has only CFF outlines.
        let table_count = usize::from(u16::from_be_bytes([data[4], data[5]]));
        let table = data[12..12 + 16 * table_count]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .find(|entry| &entry[..4] == b"SVG ")
            .unwrap();
        table[..4].copy_from_slice(b"SVG!");
        let mut face = fixture_face(name, u16::from(b'A'), false);
        face.source = fontdb::Source::Binary(Arc::new(data));
        face
    }

    #[test]
    fn named_face_prefers_color_and_keeps_the_last_equal_score() {
        let mut db = fontdb::Database::new();
        let name = "Duplicate Font";
        let text = fixture_face(name, u16::from(b'A'), false);
        let mut color = text.clone();
        let svg = include_bytes!("../resources/fonts/mixed-cff-svg-test.otf");
        color.source = fontdb::Source::Binary(Arc::new(svg));
        for face in [color.clone(), color, text] {
            db.push_face_info(face);
        }
        let later_color = db.faces().nth(1).unwrap().id;
        let (id, face) = pick_named_family_face(
            &db,
            name,
            fontdb::Weight::NORMAL,
            fontdb::Style::Normal,
            VariantStyle {
                is_bold: false,
                is_italic: false,
            },
        )
        .unwrap();
        assert_eq!(id, later_color);
        assert!(face.is_color());
        assert!(!face.is_nerd_symbol_hint);
    }

    #[test]
    fn named_family_uses_truetype_next_to_unsupported_cff_in_either_order() {
        let name = "Duplicate Font";
        let truetype = fixture_face(name, u16::from(b'A'), false);
        let cff = cff_without_color(name);
        for faces in [[truetype.clone(), cff.clone()], [cff, truetype]] {
            let mut db = fontdb::Database::new();
            for face in faces {
                db.push_face_info(face);
            }

            let fonts = loader::load_fonts_from_database(Arc::new(db), Some(name));
            let regular = fonts.face(fonts.families[0].regular).unwrap();
            assert!(regular.load().unwrap().has_truetype_outlines);
        }
    }

    #[test]
    fn named_family_can_fall_back_when_all_duplicates_are_unsupported() {
        let mut db = fontdb::Database::new();
        db.push_face_info(cff_without_color("Duplicate Font"));
        db.push_face_info(cff_without_color("Duplicate Font"));
        db.push_face_info(fixture_face("Fallback", u16::from(b'B'), false));

        let fonts =
            loader::load_fonts_from_database(Arc::new(db), Some("Duplicate Font, Fallback"));
        assert_eq!(fonts.families.len(), 1);
        let regular = fonts.families[0].regular;
        let loaded = fonts.face(regular).unwrap().load().unwrap();
        assert_ne!(
            charmap_lookup(&loader::loaded_font_ref(&loaded).unwrap(), 'B'),
            0
        );
    }
}

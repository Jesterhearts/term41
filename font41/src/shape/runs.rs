use std::ops::Range;

use harfrust::GlyphInfo;
use icu_properties::props::BinaryProperty;
use icu_properties::props::DefaultIgnorableCodePoint;
use icu_properties::props::EmojiComponent;
use icu_properties::props::EnumeratedProperty;
use icu_properties::props::GeneralCategory;
use icu_properties::props::Script as UnicodeScript;
use smol_str::SmolStr;

use crate::attrs::CellAttrs;

pub(super) fn row_text_and_col_map(cells: &[SmolStr]) -> (String, Vec<u16>) {
    let mut row_text = String::with_capacity(cells.len());
    let mut col_map = Vec::with_capacity(cells.len());

    for (col, cell) in cells.iter().enumerate() {
        let start = row_text.len();
        let mut chars = cell.chars();
        if let Some(ch) = chars.next()
            && is_orphaned_emoji_component(ch)
            && chars.next().is_none()
        {
            // Orphaned emoji components need their own cell broken from the
            // previous one.
            row_text.push('\u{200C}');
        }
        row_text.push_str(cell);
        let added = row_text.len() - start;
        for _ in 0..added {
            col_map.push(col as u16);
        }
    }

    (row_text, col_map)
}

pub(super) fn is_orphaned_emoji_component(ch: char) -> bool {
    matches!(
        GeneralCategory::for_char(ch),
        GeneralCategory::ModifierSymbol | GeneralCategory::ModifierLetter
    ) && EmojiComponent::for_char(ch)
}

pub(super) fn system_shaping_spans<'a>(
    col_map: &'a [u16],
    eligible: &'a [bool],
) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut offset = 0;
    col_map
        .chunk_by(|&a, &b| eligible[usize::from(a)] == eligible[usize::from(b)])
        .filter_map(move |bytes| {
            let start = offset;
            offset += bytes.len();
            eligible[usize::from(bytes[0])].then_some(start..offset)
        })
}

pub(super) fn system_visible(cell: &str) -> bool {
    cell.chars().any(|ch| {
        !ch.is_whitespace() && !ch.is_control() && !DefaultIgnorableCodePoint::for_char(ch)
    })
}

pub(super) fn script_runs(
    text: &str,
    col_map: &[u16],
    attrs: &[CellAttrs],
    foregrounds: Option<&[u32]>,
) -> Vec<Range<usize>> {
    let scripts = icu_properties::CodePointMapData::<UnicodeScript>::new();
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut current = None;
    for (offset, ch) in text.char_indices() {
        if offset != 0 && col_map[offset] == col_map[offset - 1] {
            continue;
        }
        let attr_mask = CellAttrs::BOLD
            | CellAttrs::ITALIC
            | CellAttrs::HIDDEN
            | CellAttrs::BLINK
            | CellAttrs::RAPID_BLINK;
        if offset != 0 {
            let previous = col_map[offset - 1] as usize;
            let col = col_map[offset] as usize;
            if (attrs[previous] ^ attrs[col]).intersects(attr_mask)
                || foregrounds.is_some_and(|colors| colors[previous] != colors[col])
            {
                ranges.push(start..offset);
                start = offset;
                current = None;
            }
        }
        let script = scripts.get(ch);
        if matches!(
            script,
            UnicodeScript::Common | UnicodeScript::Inherited | UnicodeScript::Unknown
        ) {
            continue;
        }
        if current.is_some_and(|current| current != script) {
            ranges.push(start..offset);
            start = offset;
        }
        current = Some(script);
    }
    ranges.push(start..text.len());
    ranges
}

// Keep glyphs in display order. A cluster ends at the next larger byte offset,
// which belongs to the previous group when the run is descending.
pub(super) fn cluster_ranges(
    infos: &[GlyphInfo],
    len: usize,
) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
    enum Order {
        Ascending,
        Descending,
        Reordered(Vec<usize>),
    }
    let order = if infos.is_sorted_by_key(|info| info.cluster) {
        Order::Ascending
    } else if infos.is_sorted_by(|a, b| a.cluster >= b.cluster) {
        Order::Descending
    } else {
        let mut starts: Vec<_> = infos.iter().map(|info| info.cluster as usize).collect();
        starts.sort_unstable();
        starts.dedup();
        Order::Reordered(starts)
    };

    let mut next = 0;
    let mut previous = len;
    infos
        .chunk_by(|a, b| a.cluster == b.cluster)
        .map(move |group| {
            let first = next;
            next += group.len();
            let cluster = group[0].cluster as usize;
            let end = match &order {
                Order::Ascending => infos.get(next).map_or(len, |info| info.cluster as usize),
                Order::Descending => std::mem::replace(&mut previous, cluster),
                Order::Reordered(starts) => {
                    let following = starts.partition_point(|&start| start <= cluster);
                    starts.get(following).copied().unwrap_or(len)
                }
            };
            (first..next, cluster..end.min(len))
        })
}

pub(super) fn all_visible_cells_covered(
    cells: &[SmolStr],
    has_glyph: &[bool],
) -> bool {
    has_glyph
        .iter()
        .enumerate()
        .all(|(i, &has)| has || cells[i] == " " || cells[i].is_empty())
}

pub(crate) fn glyph_cells_wide(
    cells: &[SmolStr],
    start_col: u16,
    max_consumed_col: u16,
) -> u8 {
    let start = start_col as usize;
    let mut end_excl = max_consumed_col as usize + 1;

    while end_excl < cells.len() && cells[end_excl].is_empty() {
        end_excl += 1;
    }

    end_excl.saturating_sub(start).clamp(1, u8::MAX as usize) as u8
}

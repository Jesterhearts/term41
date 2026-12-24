mod apply;
mod coverage;
mod fallback;
mod runs;
#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "system-fonts"))]
pub(crate) use apply::cell_centering_y_offset;
pub(crate) use coverage::MissingSystemCoverage;
use fallback::ShapeFallbackInputs;
use fallback::ShapeFallbackState;
use fallback::shape_with_font_fallback;
use harfrust::Direction;
use harfrust::Script;
use log::trace;
use log::warn;
use runs::all_visible_cells_covered;
pub(crate) use runs::glyph_cells_wide;
use runs::row_text_and_col_map;
use smol_str::SmolStr;

use crate::FontId;
use crate::FontSnapshot;
use crate::ShapeCache;
use crate::ShapedGlyph;
use crate::attrs::CellAttrs;
use crate::drcs;
use crate::families;
use crate::legacy;

/// Key for the ShapePlan cache.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PlanKey {
    font_id: FontId,
    direction: Direction,
    script: Option<Script>,
}

#[derive(Default)]
pub(crate) struct RowScratch {
    has_glyph: Vec<bool>,
    text: String,
    col_map: Vec<u16>,
    wants_color: Vec<bool>,
    private_use: Vec<bool>,
    preferred: Vec<Option<FontId>>,
}

pub(crate) fn shape_row(
    snapshot: &FontSnapshot,
    cache: &mut ShapeCache,
    metrics: ShapingMetrics,
    fallback_revision: usize,
    fallback_misses: &mut u64,
    cells: &[SmolStr],
    attrs: &[CellAttrs],
    foregrounds: Option<&[u32]>,
    drcs: Option<drcs::Context<'_>>,
) -> Vec<ShapedGlyph> {
    const MAX_CELLS: usize = u16::MAX as usize + 1;
    if cells.len() > MAX_CELLS
        || attrs.len() != cells.len()
        || foregrounds.is_some_and(|colors| colors.len() != cells.len())
    {
        warn!(
            "invalid row for shaping: {} cells (max {MAX_CELLS}), {} attributes, foreground count \
             {:?}",
            cells.len(),
            attrs.len(),
            foregrounds.map(<[u32]>::len),
        );
        return Vec::new();
    }

    if cells.iter().all(|cell| cell.is_empty() || cell == " ") {
        return vec![];
    }

    trace!(
        "shaping row: cells={:?}",
        cells.iter().map(|cell| cell.as_str()).collect::<Vec<_>>()
    );

    let mut scratch = std::mem::take(&mut cache.row_scratch);
    scratch.has_glyph.clear();
    scratch.has_glyph.resize(cells.len(), false);
    let mut result = Vec::new();
    add_synthetic_glyphs(cells, &mut scratch.has_glyph, &mut result, drcs);
    if all_visible_cells_covered(cells, &scratch.has_glyph) {
        cache.row_scratch = scratch;
        return result;
    }

    let fonts = &snapshot.fonts;
    let family_variants = &fonts.families;

    row_text_and_col_map(cells, &mut scratch.text, &mut scratch.col_map);
    scratch.wants_color.clear();
    scratch
        .wants_color
        .extend(cells.iter().map(|c| families::cluster_prefers_color(c)));
    scratch.private_use.clear();
    scratch
        .private_use
        .extend(cells.iter().map(|c| families::cluster_has_private_use(c)));
    let nerd_symbol_font_id = fonts
        .faces
        .iter()
        .position(|font| font.is_nerd_symbol_hint)
        .map(|index| FontId::Face(u32::try_from(index).expect("too many configured font faces")));
    scratch.preferred.clear();
    scratch
        .preferred
        .extend(attrs.iter().enumerate().map(|(col, &attrs)| {
            families::preferred_font_for_cell(
                family_variants,
                attrs,
                scratch.wants_color[col],
                scratch.private_use[col],
                nerd_symbol_font_id,
            )
        }));

    result.reserve_exact(cells.len() - result.len());
    shape_with_font_fallback(
        cache,
        fallback_revision,
        fallback_misses,
        ShapeFallbackInputs {
            cells,
            row_text: &scratch.text,
            col_map: &scratch.col_map,
            fonts,
            final_font: &snapshot.final_font,
            metrics,
            preferred: &scratch.preferred,
            wants_color: &scratch.wants_color,
            private_use: &scratch.private_use,
            attrs,
            foregrounds,
        },
        ShapeFallbackState {
            has_glyph: &mut scratch.has_glyph,
            result: &mut result,
        },
    );

    for (col, (cell, covered)) in cells
        .iter()
        .zip(scratch.has_glyph.iter().copied())
        .enumerate()
    {
        if !covered
            && cell
                .chars()
                .any(|ch| !ch.is_whitespace() && !ch.is_control())
        {
            result.push(ShapedGlyph {
                glyph_id: 0,
                font_id: FontId::Missing,
                col: col as u16,
                cells_wide: glyph_cells_wide(cells, col as u16, col as u16),
                x_scale: 1.0,
                x_offset: 0.0,
                x_advance: metrics.cell_width as f32,
                y_offset: 0.0,
            });
        }
    }
    cache.row_scratch = scratch;
    result
}

#[derive(Clone, Copy)]
pub(super) struct ShapingMetrics {
    pub(super) font_size: f32,
    pub(super) cell_width: u32,
    // Width measurement needs neither a vertical position nor a fitted outline.
    pub(super) vertical: Option<(u32, f32)>,
}

fn add_synthetic_glyphs(
    cells: &[SmolStr],
    has_glyph: &mut [bool],
    result: &mut Vec<ShapedGlyph>,
    drcs: Option<drcs::Context<'_>>,
) {
    for (col, cell) in cells.iter().enumerate() {
        if let Some(glyph_id) = legacy::encode_single(cell) {
            result.push(ShapedGlyph {
                glyph_id,
                font_id: FontId::CellGraphic,
                col: col as u16,
                cells_wide: 1,
                x_scale: 1.0,
                x_offset: 0.0,
                x_advance: 0.0,
                y_offset: 0.0,
            });
            has_glyph[col] = true;
        } else if cell.len() == 4
            && let Some(slot) = cell.chars().next().and_then(crate::glyph::Slot::new)
            && let Some(glyph) = drcs.and_then(|ctx| ctx.glyphs.registration(slot))
        {
            let blank = cells
                .get(col + 1)
                .is_some_and(|next| next.is_empty() || next == " ");
            result.push(ShapedGlyph {
                glyph_id: slot.id(),
                font_id: FontId::Glossary,
                col: col as u16,
                cells_wide: if blank { glyph.width() } else { 1 },
                x_scale: 1.0,
                x_offset: 0.0,
                x_advance: 0.0,
                y_offset: 0.0,
            });
            has_glyph[col] = true;
        } else if let Some(glyph_id) = drcs::decode_cell(cell) {
            // An undefined downloaded slot has no glyph, but still occupies a
            // cell and must not fall through to Unicode font fallback.
            has_glyph[col] = true;
            if !drcs.is_some_and(|context| drcs::is_defined(context, glyph_id)) {
                continue;
            }
            result.push(ShapedGlyph {
                glyph_id,
                font_id: FontId::Drcs,
                col: col as u16,
                cells_wide: 1,
                x_scale: 1.0,
                x_offset: 0.0,
                x_advance: 0.0,
                y_offset: 0.0,
            });
        }
    }
}

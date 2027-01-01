use std::collections::BTreeMap;

use harfrust::Buffer;
use smol_str::SmolStr;

use super::ShapingMetrics;
use super::runs::cluster_ranges;
use super::runs::glyph_cells_wide;
use crate::FontId;
use crate::ShapedGlyph;
use crate::loader::LoadedFont;
use crate::rasterize::outline_glyph_bounds;

pub(super) struct ApplyShapedInputs<'a> {
    pub(super) metrics: ShapingMetrics,
    pub(super) cells: &'a [SmolStr],
    pub(super) col_map: &'a [u16],
    pub(super) font_id: FontId,
    pub(super) loaded: &'a LoadedFont,
    pub(super) font_ref: &'a read_fonts::FontRef<'a>,
    pub(super) output: &'a Buffer,
    pub(super) preferred: &'a [Option<FontId>],
    pub(super) private_use: &'a [bool],
    pub(super) mode: ApplyMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ApplyMode {
    Preferred,
    Fallback,
}

pub(super) struct ApplyShapedState<'a> {
    pub(super) has_glyph: &'a mut [bool],
    pub(super) result: &'a mut Vec<ShapedGlyph>,
    pub(super) partial: &'a mut BTreeMap<u16, PartialCluster>,
}

pub(super) struct PartialCluster {
    pub(super) last_col: u16,
    pub(super) glyphs: Vec<ShapedGlyph>,
}

pub(super) fn apply_shaped_output(
    inputs: &ApplyShapedInputs<'_>,
    state: &mut ApplyShapedState<'_>,
) -> bool {
    let mut overlaps_uncovered = false;
    let infos = inputs.output.glyph_infos();
    let positions = inputs.output.glyph_positions();
    let scale = inputs.metrics.font_size / inputs.loaded.units_per_em;

    let is_preferred = inputs.mode == ApplyMode::Preferred;
    let space_glyph_id = if inputs.loaded.has_outlines {
        0
    } else {
        crate::charmap::charmap_lookup(inputs.font_ref, ' ')
    };

    for (glyphs, bytes) in cluster_ranges(infos, inputs.col_map.len()) {
        let Some(&col) = inputs.col_map.get(bytes.start) else {
            continue;
        };
        let max_col = inputs.col_map[bytes.end - 1];
        let covered = &mut state.has_glyph[usize::from(col)..=usize::from(max_col)];
        if covered.contains(&true) {
            overlaps_uncovered |= !is_preferred && covered.contains(&false);
            continue;
        }

        if is_preferred {
            match inputs.preferred[col as usize] {
                Some(pref_idx) => {
                    if inputs.font_id != pref_idx {
                        continue;
                    }
                }
                None => {
                    if !inputs.loaded.is_color {
                        continue;
                    }
                }
            }
        }

        let output_before = state.result.len();
        let mut pen_x = 0.0;
        let mut missing_glyph = false;
        let needs_color = is_preferred && inputs.preferred[col as usize].is_none();
        let cells_wide = glyph_cells_wide(inputs.cells, col, max_col);
        let mut has_color_glyph = false;
        for (info, pos) in infos[glyphs.clone()].iter().zip(&positions[glyphs]) {
            let glyph_id = info.glyph_id as u16;
            let x_offset = pen_x + pos.x_offset as f32 * scale;
            let x_advance = pos.x_advance as f32 * scale;
            pen_x += x_advance;
            if glyph_id == 0 {
                missing_glyph = true;
                continue;
            }
            let color_glyph = inputs.loaded.is_color
                && (needs_color || !inputs.loaded.has_outlines)
                && crate::rasterize::has_standalone_color_glyph(inputs.font_ref, glyph_id);
            has_color_glyph |= color_glyph;
            if !inputs.loaded.has_outlines
                && inputs.cells[col as usize].as_str() != " "
                && !color_glyph
                && u32::from(glyph_id) != space_glyph_id
            {
                missing_glyph = true;
                continue;
            }
            let y_offset = pos.y_offset as f32 * scale
                + inputs
                    .metrics
                    .vertical
                    .map_or(0.0, |(cell_height, ascent)| {
                        symbol_cell_y_offset(
                            inputs.private_use[col as usize],
                            &inputs.loaded.shaping_font,
                            inputs.font_ref,
                            glyph_id,
                            scale,
                            cell_height,
                            ascent,
                        )
                    });

            // Design decision: every face in the bounded static fallback chain
            // renders at native width (`x_scale = 1.0`) without horizontal
            // squeezing, even though `font_system_metrics` derives cell width
            // solely from the primary ASCII text family. We intentionally
            // accept horizontal overhang into adjacent cells (including for
            // wide fallback or proportional symbol glyphs) rather than fitting
            // outlines in the shaping hot path: native width keeps row shaping
            // free of per-glyph outline bounds walks, preserves Powerline and
            // Nerd Font seams, and avoids distorting glyphs that extend past
            // one cell.
            state.result.push(ShapedGlyph {
                glyph_id,
                font_id: inputs.font_id,
                col,
                cells_wide,
                x_scale: 1.0,
                x_offset,
                x_advance,
                y_offset,
            });
        }
        let rejected = needs_color && !has_color_glyph;
        if rejected {
            state.result.truncate(output_before);
        } else if missing_glyph && state.result.len() != output_before {
            let glyphs = state.result.split_off(output_before);
            state.partial.entry(col).or_insert(PartialCluster {
                last_col: max_col,
                glyphs,
            });
        } else if state.result.len() != output_before {
            covered.fill(true);
        }
    }
    overlaps_uncovered
}

fn symbol_cell_y_offset(
    private_use: bool,
    model: &harfrust::Font,
    font: &read_fonts::FontRef<'_>,
    glyph_id: u16,
    scale: f32,
    cell_height: u32,
    baseline: f32,
) -> f32 {
    if !private_use {
        return 0.0;
    }

    let Some([_, y_min, _, y_max]) = outline_glyph_bounds(Some(model), font, glyph_id, scale)
    else {
        return 0.0;
    };

    cell_centering_y_offset(cell_height as f32, baseline, y_min, y_max)
}

pub(crate) fn cell_centering_y_offset(
    cell_height: f32,
    baseline: f32,
    y_min: f32,
    y_max: f32,
) -> f32 {
    let glyph_height = y_max - y_min;
    if glyph_height <= 0.0 {
        return 0.0;
    }

    let current_top = baseline - y_max;
    let desired_top = ((cell_height - glyph_height) * 0.5).max(0.0);
    current_top - desired_top
}

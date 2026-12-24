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
    SystemColor,
    SystemText,
    SystemFit,
}

pub(super) struct ApplyShapedState<'a> {
    pub(super) has_glyph: &'a mut [bool],
    pub(super) result: &'a mut Vec<ShapedGlyph>,
    pub(super) partial: &'a mut BTreeMap<u16, PartialCluster>,
    pub(super) rejected_oversized: bool,
}

pub(super) struct PartialCluster {
    pub(super) last_col: u16,
    pub(super) glyphs: Vec<ShapedGlyph>,
}

struct ApplyPolicy {
    retry_overlaps: bool,
    check_preferred_face: bool,
    require_color: bool,
    fit_to_cell: bool,
    report_oversized_text: bool,
    allow_oversized_text: bool,
}

impl From<ApplyMode> for ApplyPolicy {
    fn from(mode: ApplyMode) -> Self {
        Self {
            retry_overlaps: mode == ApplyMode::Fallback,
            check_preferred_face: mode == ApplyMode::Preferred,
            require_color: mode == ApplyMode::SystemColor,
            fit_to_cell: matches!(
                mode,
                ApplyMode::SystemText | ApplyMode::SystemColor | ApplyMode::SystemFit
            ),
            report_oversized_text: mode == ApplyMode::SystemText,
            allow_oversized_text: mode == ApplyMode::SystemFit,
        }
    }
}

pub(super) fn apply_shaped_output(
    inputs: &ApplyShapedInputs<'_>,
    state: &mut ApplyShapedState<'_>,
) -> bool {
    let mut overlaps_uncovered = false;
    let infos = inputs.output.glyph_infos();
    let positions = inputs.output.glyph_positions();
    let scale = inputs.metrics.font_size / inputs.loaded.units_per_em;

    let policy = ApplyPolicy::from(inputs.mode);
    let space_glyph_id = if inputs.loaded.has_truetype_outlines {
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
            overlaps_uncovered |= policy.retry_overlaps && covered.contains(&false);
            continue;
        }

        if policy.check_preferred_face {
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
        let needs_color = policy.require_color
            || (policy.check_preferred_face && inputs.preferred[col as usize].is_none());
        let cells_wide = glyph_cells_wide(inputs.cells, col, max_col);
        let mut ink_left = f32::INFINITY;
        let mut ink_right = f32::NEG_INFINITY;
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
                && (needs_color || policy.fit_to_cell || !inputs.loaded.has_truetype_outlines)
                && crate::rasterize::has_standalone_color_glyph(inputs.font_ref, glyph_id);
            has_color_glyph |= color_glyph;
            if !inputs.loaded.has_truetype_outlines
                && inputs.cells[col as usize].as_str() != " "
                && !color_glyph
                && u32::from(glyph_id) != space_glyph_id
            {
                missing_glyph = true;
                continue;
            }
            if policy.fit_to_cell
                && !color_glyph
                && let Some([left, _, right, _]) =
                    outline_glyph_bounds(inputs.font_ref, glyph_id, scale)
            {
                ink_left = ink_left.min(x_offset + left);
                ink_right = ink_right.max(x_offset + right);
            }
            let y_offset = pos.y_offset as f32 * scale
                + inputs
                    .metrics
                    .vertical
                    .map_or(0.0, |(cell_height, ascent)| {
                        symbol_cell_y_offset(
                            inputs.private_use[col as usize],
                            inputs.font_ref,
                            glyph_id,
                            scale,
                            cell_height,
                            ascent,
                        )
                    });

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
        let capacity = inputs.metrics.cell_width as f32 * f32::from(cells_wide);
        let oversized = policy.fit_to_cell && ink_right - ink_left > capacity + 1.0;
        if policy.report_oversized_text && oversized && !has_color_glyph && !missing_glyph {
            state.rejected_oversized = true;
        }
        let rejected = if policy.allow_oversized_text {
            has_color_glyph || missing_glyph
        } else {
            oversized || (needs_color && !has_color_glyph)
        };
        if rejected {
            state.result.truncate(output_before);
        } else if missing_glyph && state.result.len() != output_before {
            let glyphs = state.result.split_off(output_before);
            state.partial.entry(col).or_insert(PartialCluster {
                last_col: max_col,
                glyphs,
            });
        } else if state.result.len() != output_before {
            if policy.fit_to_cell
                && !has_color_glyph
                && ink_left.is_finite()
                && ink_right.is_finite()
            {
                let (x_scale, shift) = if oversized {
                    crate::rasterize::fit_outline_x(ink_left, ink_right, capacity)
                } else {
                    (
                        1.0,
                        (-ink_left)
                            .max(0.0)
                            .min((capacity - ink_right).max(-ink_left)),
                    )
                };
                for glyph in &mut state.result[output_before..] {
                    glyph.x_scale = x_scale;
                    glyph.x_offset = glyph.x_offset * x_scale + shift;
                }
            }
            covered.fill(true);
        }
    }
    overlaps_uncovered
}

fn symbol_cell_y_offset(
    private_use: bool,
    font: &read_fonts::FontRef<'_>,
    glyph_id: u16,
    scale: f32,
    cell_height: u32,
    baseline: f32,
) -> f32 {
    if !private_use {
        return 0.0;
    }

    let Some([_, y_min, _, y_max]) = outline_glyph_bounds(font, glyph_id, scale) else {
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

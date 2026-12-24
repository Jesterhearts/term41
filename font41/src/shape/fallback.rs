use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ops::Range;

use harfrust::Buffer;
use harfrust::ShapeOptions;
use harfrust::ShaperFont;
use icu_properties::props::BinaryProperty;
use icu_properties::props::EnumeratedProperty;
use icu_properties::props::GeneralCategory;
use icu_properties::props::UnifiedIdeograph;
use log::warn;
use read_fonts::collections::IntSet;
use smol_str::SmolStr;

use super::PlanKey;
use super::ShapingMetrics;
use super::apply::ApplyMode;
use super::apply::ApplyShapedInputs;
use super::apply::ApplyShapedState;
use super::apply::apply_shaped_output;
use super::coverage::cluster_covered;
use super::runs::all_visible_cells_covered;
use super::runs::script_runs;
use super::runs::system_shaping_spans;
use super::runs::system_visible;
use crate::FontId;
use crate::ShapeCache;
use crate::ShapedGlyph;
use crate::attrs::CellAttrs;
use crate::families::FamilyVariants;
use crate::families::{
    self,
};
use crate::loader::FontSet;
use crate::loader::LoadedFont;
use crate::loader::load_font_candidate;
use crate::loader::loaded_font_ref;

pub(super) struct ShapeFallbackInputs<'a> {
    pub(super) cells: &'a [SmolStr],
    pub(super) row_text: &'a str,
    pub(super) col_map: &'a [u16],
    pub(super) fonts: &'a FontSet,
    pub(super) final_font: &'a LoadedFont,
    pub(super) metrics: ShapingMetrics,
    pub(super) preferred: &'a [Option<FontId>],
    pub(super) wants_color: &'a [bool],
    pub(super) private_use: &'a [bool],
    pub(super) attrs: &'a [CellAttrs],
    pub(super) foregrounds: Option<&'a [u32]>,
}

pub(super) struct ShapeFallbackState<'a> {
    pub(super) has_glyph: &'a mut [bool],
    pub(super) result: &'a mut Vec<ShapedGlyph>,
}

pub(super) fn shape_with_font_fallback(
    cache: &mut ShapeCache,
    fallback_revision: usize,
    fallback_misses: &mut u64,
    inputs: ShapeFallbackInputs<'_>,
    state: ShapeFallbackState<'_>,
) {
    let runs = script_runs(
        inputs.row_text,
        inputs.col_map,
        inputs.attrs,
        inputs.foregrounds,
    );
    let mut full_run_shapes = HashMap::new();
    let mut partial = BTreeMap::new();
    let mut apply_state = ApplyShapedState {
        has_glyph: state.has_glyph,
        result: state.result,
        partial: &mut partial,
        rejected_oversized: false,
    };
    let preferred_fonts = inputs.fonts.configured_font_ids().map(|id| (id, None));
    if shape_with_font_pass(
        &mut cache.plan_cache,
        &inputs,
        &runs,
        ApplyMode::Preferred,
        preferred_fonts,
        &mut full_run_shapes,
        &mut apply_state,
    ) {
        return;
    }
    shape_with_system_fonts(
        cache,
        fallback_revision,
        fallback_misses,
        &inputs,
        &runs,
        ApplyMode::SystemColor,
        &mut apply_state,
    );
    if all_visible_cells_covered(inputs.cells, apply_state.has_glyph) {
        return;
    }
    let fallback_fonts = fallback_font_order(inputs.fonts);
    if shape_with_font_pass(
        &mut cache.plan_cache,
        &inputs,
        &runs,
        ApplyMode::Fallback,
        fallback_fonts,
        &mut full_run_shapes,
        &mut apply_state,
    ) {
        return;
    }
    shape_with_system_fonts(
        cache,
        fallback_revision,
        fallback_misses,
        &inputs,
        &runs,
        ApplyMode::SystemText,
        &mut apply_state,
    );
    if inputs.metrics.vertical.is_some()
        && apply_state.rejected_oversized
        && !all_visible_cells_covered(inputs.cells, apply_state.has_glyph)
    {
        shape_with_system_fonts(
            cache,
            fallback_revision,
            fallback_misses,
            &inputs,
            &runs,
            ApplyMode::SystemFit,
            &mut apply_state,
        );
    }
    for (col, cluster) in partial {
        let covered = &mut state.has_glyph[usize::from(col)..=usize::from(cluster.last_col)];
        if !covered.contains(&true) {
            state.result.extend(cluster.glyphs);
            covered.fill(true);
        }
    }
}

pub(super) fn shape_with_font_pass(
    plan_cache: &mut HashMap<PlanKey, harfrust::ShapePlan>,
    inputs: &ShapeFallbackInputs<'_>,
    runs: &[Range<usize>],
    mode: ApplyMode,
    candidates: impl IntoIterator<Item = (FontId, Option<FamilyVariants>)>,
    full_run_shapes: &mut HashMap<(FontId, usize), Buffer>,
    state: &mut ApplyShapedState<'_>,
) -> bool {
    let preferred_pass = mode == ApplyMode::Preferred;
    let metrics = inputs.metrics;
    let mut styled_attempts = HashMap::new();
    for (font_id, styled_family) in candidates {
        if preferred_pass
            && !font_is_useful_for_preferred_pass(
                font_id,
                inputs.fonts,
                inputs.final_font,
                inputs.preferred,
                inputs.wants_color,
                state.has_glyph,
                inputs.cells,
            )
        {
            continue;
        }
        if let Some(family) = styled_family
            && !runs.iter().any(|run| {
                let col_map = &inputs.col_map[run.clone()];
                let Some((&first, &last)) = col_map.first().zip(col_map.last()) else {
                    return false;
                };
                let columns = usize::from(first)..=usize::from(last);
                styled_fallback_face(family, inputs.attrs[usize::from(first)]) == font_id
                    && !all_visible_cells_covered(
                        &inputs.cells[columns.clone()],
                        &state.has_glyph[columns],
                    )
            })
        {
            continue;
        }

        let Some(font_candidate) = load_font_candidate(font_id, inputs.fonts, inputs.final_font)
        else {
            continue;
        };
        let loaded = font_candidate.as_loaded();
        let Ok(font_ref) = loaded_font_ref(loaded) else {
            continue;
        };
        let shaper = ShaperFont::new(&loaded.shaping_font);

        for (run_index, run) in runs.iter().enumerate() {
            let col_map = &inputs.col_map[run.clone()];
            let Some((&first, &last)) = col_map.first().zip(col_map.last()) else {
                continue;
            };
            if let Some(family) = styled_family
                && styled_fallback_face(family, inputs.attrs[usize::from(first)]) != font_id
            {
                continue;
            }
            let columns = usize::from(first)..=usize::from(last);
            if !columns.clone().any(|col| {
                let cell = &inputs.cells[col];
                !state.has_glyph[col]
                    && !cell.is_empty()
                    && cell != " "
                    && (!preferred_pass
                        || match inputs.preferred[col] {
                            Some(preferred) => preferred == font_id,
                            None => loaded.is_color,
                        })
                    && may_supply_glyph(&shaper, cell)
            }) {
                continue;
            }
            let cache_key = (font_id, run_index);
            if !preferred_pass
                && (styled_family.is_some() || styled_attempts.contains_key(&cache_key))
            {
                // Coverage only grows. New coverage can make a cluster overlap
                // and require reshaping its uncovered span.
                let covered = state.has_glyph[columns].iter().filter(|&&has| has).count();
                if styled_attempts.insert(cache_key, covered) == Some(covered) {
                    continue;
                }
            }
            let buffer = if let Some(buffer) = full_run_shapes.remove(&cache_key) {
                buffer
            } else {
                let Some(buffer) = shape_range(
                    inputs.row_text,
                    run.clone(),
                    font_id,
                    &shaper,
                    plan_cache,
                    None,
                ) else {
                    continue;
                };
                buffer
            };

            let shaped = ApplyShapedInputs {
                metrics,
                cells: inputs.cells,
                col_map,
                font_id,
                loaded,
                font_ref: &font_ref,
                output: &buffer,
                preferred: inputs.preferred,
                private_use: inputs.private_use,
                mode,
            };
            if apply_shaped_output(&shaped, state) {
                retry_uncovered_spans(
                    plan_cache,
                    inputs.row_text,
                    run.start,
                    &shaper,
                    &shaped,
                    state,
                );
            }
            // Later passes can use the same full-run shape even if new
            // coverage changes which parts of it they can apply.
            if (preferred_pass || styled_family.is_some()) && full_run_shapes.len() < 16 {
                full_run_shapes.insert(cache_key, buffer);
            }
        }

        if all_visible_cells_covered(inputs.cells, state.has_glyph) {
            return true;
        }
    }
    false
}

fn retry_uncovered_spans(
    plan_cache: &mut HashMap<PlanKey, harfrust::ShapePlan>,
    row_text: &str,
    run_start: usize,
    shaper: &ShaperFont<'_, '_>,
    shaped: &ApplyShapedInputs<'_>,
    state: &mut ApplyShapedState<'_>,
) {
    let col_map = shaped.col_map;
    let mut start = 0;
    while start < col_map.len() {
        let covered = state.has_glyph[usize::from(col_map[start])];
        let end = start
            + col_map[start..]
                .iter()
                .take_while(|&&col| state.has_glyph[usize::from(col)] == covered)
                .count();
        if !covered
            && let Some(retry) = shape_range(
                row_text,
                run_start + start..run_start + end,
                shaped.font_id,
                shaper,
                plan_cache,
                Some(shaped.output),
            )
        {
            apply_shaped_output(
                &ApplyShapedInputs {
                    col_map: &col_map[start..end],
                    output: &retry,
                    ..*shaped
                },
                state,
            );
        }
        start = end;
    }
}

struct SystemCluster<'a> {
    text: &'a str,
    may_supply: bool,
    last_face: Option<(usize, bool)>,
}

impl SystemCluster<'_> {
    fn covered_by(
        &mut self,
        index: usize,
        coverage: &IntSet<u32>,
    ) -> bool {
        if let Some((last_index, covered)) = self.last_face
            && last_index == index
        {
            return covered;
        }
        let covered = cluster_covered(coverage, self.text);
        self.may_supply |= covered;
        self.last_face = Some((index, covered));
        covered
    }
}

fn shape_with_system_fonts(
    cache: &mut ShapeCache,
    fallback_revision: usize,
    fallback_misses: &mut u64,
    inputs: &ShapeFallbackInputs<'_>,
    runs: &[Range<usize>],
    mode: ApplyMode,
    state: &mut ApplyShapedState<'_>,
) {
    if inputs.fonts.system.faces.is_empty() {
        return;
    }
    let metrics = inputs.metrics;
    let color_only = mode == ApplyMode::SystemColor;
    let coverage = if fallback_revision == 0 {
        None
    } else {
        inputs.fonts.system.coverage.get()
    };
    let missing = &mut cache.missing_system_coverage;
    missing.prepare(inputs.fonts.id, fallback_revision);
    let mut cluster_indices = HashMap::new();
    let mut clusters = Vec::new();
    let mut remaining = Vec::new();
    let mut eligible = Vec::new();
    let mut eligible_columns = Vec::new();
    for run in runs {
        let col_map = &inputs.col_map[run.clone()];
        let Some(&first) = col_map.first() else {
            continue;
        };
        let Some(&last) = col_map.last() else {
            continue;
        };
        cluster_indices.clear();
        clusters.clear();
        remaining.clear();
        for col in usize::from(first)..=usize::from(last) {
            // An unrelated font can assign a different meaning to the same
            // private-use code. Only the selected faces may supply it.
            if state.has_glyph[col]
                || inputs.private_use[col]
                || (color_only && !inputs.wants_color[col])
            {
                continue;
            }
            let cell = &inputs.cells[col];
            let cluster = cluster_indices.entry(cell.as_str()).or_insert_with(|| {
                // Composition can choose different pairs in different faces.
                // Only reject single scalars using the combined coverage.
                let candidate = system_visible(cell)
                    && if cell.chars().nth(1).is_some() {
                        !missing.contains(cell, color_only)
                    } else {
                        coverage.is_none_or(|set| cluster_covered(set, cell))
                    };
                candidate.then(|| {
                    let index = clusters.len();
                    clusters.push(SystemCluster {
                        text: cell,
                        may_supply: false,
                        last_face: None,
                    });
                    index
                })
            });
            if let Some(index) = *cluster {
                remaining.push((col, index));
            }
        }
        if remaining.is_empty() {
            continue;
        }
        if fallback_revision == 0 {
            *fallback_misses = fallback_misses.wrapping_add(1);
            inputs.fonts.system.request_scan();
            return;
        }
        let mut segment = Buffer::new();
        segment.push_str(&inputs.row_text[run.clone()]);
        segment.guess_segment_properties();
        for (index, face) in inputs.fonts.system.faces.iter().enumerate() {
            let Some(coverage) = face.coverage() else {
                continue;
            };
            if color_only && !coverage.is_color {
                continue;
            }
            eligible.clear();
            for &(col, cluster) in &remaining {
                if clusters[cluster].covered_by(index, &coverage.codepoints) {
                    eligible.push(col);
                }
            }
            if eligible.is_empty() {
                continue;
            }
            if !face.published_at(fallback_revision) {
                // Reserve only the cells this face could supply. Other cells
                // in the run can still use or request later faces this frame.
                *fallback_misses = fallback_misses.wrapping_add(1);
                inputs.fonts.system.request_face(index);
                remaining.retain(|(col, _)| eligible.binary_search(col).is_err());
                if remaining.is_empty() {
                    break;
                }
                continue;
            }
            let Some(loaded) = face.loaded() else {
                continue;
            };
            let Ok(font_ref) = loaded_font_ref(loaded) else {
                continue;
            };
            let shaper = ShaperFont::new(&loaded.shaping_font);
            let font_id = FontId::System(u32::try_from(index).expect("too many system font faces"));
            eligible_columns.resize(inputs.cells.len(), false);
            for &col in &eligible {
                eligible_columns[col] = true;
            }
            for span in system_shaping_spans(col_map, &eligible_columns) {
                let Some(buffer) = shape_range(
                    inputs.row_text,
                    run.start + span.start..run.start + span.end,
                    font_id,
                    &shaper,
                    &mut cache.plan_cache,
                    Some(&segment),
                ) else {
                    continue;
                };
                apply_shaped_output(
                    &ApplyShapedInputs {
                        metrics,
                        cells: inputs.cells,
                        col_map: &col_map[span],
                        font_id,
                        loaded,
                        font_ref: &font_ref,
                        output: &buffer,
                        preferred: inputs.preferred,
                        private_use: inputs.private_use,
                        mode,
                    },
                    state,
                );
            }
            for &col in &eligible {
                eligible_columns[col] = false;
            }
            remaining.retain(|&(col, _)| !state.has_glyph[col]);
            if remaining.is_empty() {
                break;
            }
        }
        if coverage.is_some() {
            for &(col, cluster) in &remaining {
                if !clusters[cluster].may_supply {
                    missing.record(&inputs.cells[col], color_only);
                }
            }
        }
    }
}

fn shape_range(
    row_text: &str,
    range: Range<usize>,
    font_id: FontId,
    shaper: &ShaperFont<'_, '_>,
    plan_cache: &mut HashMap<PlanKey, harfrust::ShapePlan>,
    segment: Option<&Buffer>,
) -> Option<Buffer> {
    let mut buffer = Buffer::new();
    buffer.push_str(&row_text[range.clone()]);
    // Keep joining context without forming a ligature across
    // a face or foreground boundary.
    buffer.set_pre_context(&row_text[..range.start]);
    buffer.set_post_context(&row_text[range.end..]);
    if let Some(segment) = segment {
        buffer.set_direction(segment.direction());
        buffer.set_script(segment.script());
        buffer.set_language(segment.language().cloned());
    } else {
        buffer.guess_segment_properties();
    }

    let direction = buffer.direction();
    let script = buffer.script();
    let key = PlanKey {
        font_id,
        direction,
        script,
    };
    let plan = plan_cache.entry(key).or_insert_with(|| {
        harfrust::ShapePlan::new(shaper, direction, script, buffer.language(), &[])
    });
    if let Err(err) = harfrust::shape(shaper, &mut buffer, ShapeOptions::new().plan(Some(plan))) {
        warn!("failed to shape row with font {font_id:?}: {err}");
        return None;
    }
    Some(buffer)
}

pub(super) fn fallback_font_order(fonts: &FontSet) -> Vec<(FontId, Option<FamilyVariants>)> {
    let mut order = Vec::new();
    let mut in_family = vec![false; fonts.faces.len()];
    for family in &fonts.families {
        let members = [
            Some(family.regular),
            family.bold,
            family.italic,
            family.bold_italic,
        ];
        let indices = members.into_iter().flatten();
        order.extend(indices.clone().map(|idx| (idx, Some(*family))));
        for id in indices {
            order.push((id, None));
            if let FontId::Face(index) = id {
                in_family[index as usize] = true;
            }
        }
    }
    order.extend(
        fonts
            .configured_font_ids()
            .filter(|id| !matches!(*id, FontId::Face(index) if in_family[index as usize]))
            .map(|id| (id, None)),
    );
    order
}

fn styled_fallback_face(
    family: FamilyVariants,
    attrs: CellAttrs,
) -> FontId {
    let (index, _, _) = families::pick_variant(
        std::slice::from_ref(&family),
        attrs.contains(CellAttrs::BOLD),
        attrs.contains(CellAttrs::ITALIC),
    );
    index
}

fn may_supply_glyph(
    shaper: &ShaperFont<'_, '_>,
    cell: &str,
) -> bool {
    let mut chars = cell.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    // Do not rule out normalization, mirrored glyphs, or multi-scalar
    // clusters by looking at their individual cmap entries.
    let simple = chars.next().is_none()
        && (ch.is_ascii_alphanumeric()
            || UnifiedIdeograph::for_char(ch)
            || GeneralCategory::for_char(ch) == GeneralCategory::PrivateUse);
    !simple || shaper.nominal_glyph(ch.into()).is_some()
}

fn font_is_useful_for_preferred_pass(
    font_id: FontId,
    fonts: &FontSet,
    final_font: &LoadedFont,
    preferred: &[Option<FontId>],
    wants_color: &[bool],
    has_glyph: &[bool],
    cells: &[SmolStr],
) -> bool {
    preferred.iter().enumerate().any(|(col, preferred)| {
        if has_glyph[col] || cells[col] == " " || cells[col].is_empty() {
            return false;
        }

        match preferred {
            Some(preferred_id) => *preferred_id == font_id,
            None if wants_color[col] => match font_id {
                FontId::EmbeddedFallback => final_font.is_color,
                _ => fonts.face(font_id).is_some_and(|font| font.is_color_hint),
            },
            None => false,
        }
    })
}

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;

use harfrust::Buffer;
use harfrust::Direction;
use harfrust::GlyphInfo;
use harfrust::Script;
use harfrust::ShapeOptions;
use harfrust::ShaperFont;
use icu_properties::props::BinaryProperty;
use icu_properties::props::DefaultIgnorableCodePoint;
use icu_properties::props::EmojiComponent;
use icu_properties::props::EnumeratedProperty;
use icu_properties::props::GeneralCategory;
use icu_properties::props::Script as UnicodeScript;
use icu_properties::props::UnifiedIdeograph;
use log::trace;
use log::warn;
use read_fonts::collections::IntSet;
use smol_str::SmolStr;

use crate::FontSystem;
use crate::ShapedGlyph;
use crate::attrs::CellAttrs;
use crate::drcs;
use crate::families;
use crate::families::FamilyVariants;
use crate::legacy;
use crate::loader::FontSet;
use crate::loader::FontSetId;
use crate::loader::LoadedFont;
use crate::loader::load_font_candidate;
use crate::loader::loaded_font_ref;
use crate::rasterize::outline_glyph_bounds;

/// Key for the ShapePlan cache.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PlanKey {
    font_index: usize,
    direction: Direction,
    script: Option<Script>,
}

/// Only caches clusters no eligible system face claims to cover. Shaping
/// failures can depend on adjacent cells or grid metrics and are not cached.
#[derive(Default)]
pub(crate) struct MissingSystemCoverage {
    context: Option<(FontSetId, usize)>,
    clusters: HashSet<(SmolStr, bool)>,
}

impl MissingSystemCoverage {
    fn prepare(
        &mut self,
        font_set: FontSetId,
        revision: usize,
    ) {
        let context = Some((font_set, revision));
        if self.context != context {
            self.clusters.clear();
            self.context = context;
        }
    }

    fn record(
        &mut self,
        cell: &SmolStr,
        color_only: bool,
    ) {
        const MAX_CLUSTERS: usize = 1024;
        const MAX_CLUSTER_BYTES: usize = 128;
        if cell.len() > MAX_CLUSTER_BYTES || cell.chars().nth(1).is_none() {
            return;
        }
        let key = (cell.clone(), color_only);
        if self.clusters.len() == MAX_CLUSTERS && !self.clusters.contains(&key) {
            self.clusters.clear();
        }
        self.clusters.insert(key);
    }
}

pub(crate) fn shape_row(
    font_system: &mut FontSystem,
    cells: &[SmolStr],
    attrs: &[CellAttrs],
    foregrounds: Option<&[u32]>,
    drcs: Option<drcs::Context<'_>>,
    fit_oversized: bool,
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

    let mut has_glyph = vec![false; cells.len()];
    let mut result = Vec::new();
    add_synthetic_glyphs(cells, &mut has_glyph, &mut result, drcs);
    if all_visible_cells_covered(cells, &has_glyph) {
        return result;
    }

    let fonts = font_system.fonts.clone();
    let font_faces = &fonts.faces;
    let family_variants = &fonts.families;
    let final_font_index = fonts.final_font_index();

    let (row_text, col_map) = row_text_and_col_map(cells);
    let wants_color: Vec<bool> = cells
        .iter()
        .map(|c| families::cluster_prefers_color(c))
        .collect();
    let private_use: Vec<bool> = cells
        .iter()
        .map(|c| families::cluster_has_private_use(c))
        .collect();
    let nerd_symbol_font_index = font_faces.iter().position(|font| font.is_nerd_symbol_hint);
    let preferred = preferred_fonts_for_cells(
        cells,
        attrs,
        family_variants,
        final_font_index,
        &wants_color,
        &private_use,
        nerd_symbol_font_index,
    );

    result.reserve_exact(cells.len() - result.len());
    shape_with_font_fallback(
        font_system,
        ShapeFallbackInputs {
            cells,
            row_text: &row_text,
            col_map: &col_map,
            fonts: &fonts,
            family_variants,
            preferred: &preferred,
            wants_color: &wants_color,
            private_use: &private_use,
            attrs,
            foregrounds,
            fit_oversized,
        },
        ShapeFallbackState {
            has_glyph: &mut has_glyph,
            result: &mut result,
        },
    );

    for (col, (cell, covered)) in cells.iter().zip(has_glyph).enumerate() {
        if !covered
            && cell
                .chars()
                .any(|ch| !ch.is_whitespace() && !ch.is_control())
        {
            result.push(ShapedGlyph {
                glyph_id: 0,
                font_index: crate::rasterize::MISSING_FONT_INDEX,
                col: col as u16,
                cells_wide: glyph_cells_wide(cells, col as u16, col as u16),
                x_scale: 1.0,
                x_offset: 0.0,
                x_advance: font_system.cell_width as f32,
                y_offset: 0.0,
            });
        }
    }
    result
}

struct ShapeFallbackInputs<'a> {
    cells: &'a [SmolStr],
    row_text: &'a str,
    col_map: &'a [u16],
    fonts: &'a FontSet,
    family_variants: &'a [FamilyVariants],
    preferred: &'a [Option<usize>],
    wants_color: &'a [bool],
    private_use: &'a [bool],
    attrs: &'a [CellAttrs],
    foregrounds: Option<&'a [u32]>,
    fit_oversized: bool,
}

struct ShapeFallbackState<'a> {
    has_glyph: &'a mut [bool],
    result: &'a mut Vec<ShapedGlyph>,
}

struct ApplyShapedInputs<'a> {
    metrics: ShapingMetrics,
    cells: &'a [SmolStr],
    col_map: &'a [u16],
    font_idx: usize,
    loaded: &'a LoadedFont,
    font_ref: &'a read_fonts::FontRef<'a>,
    output: &'a Buffer,
    preferred: &'a [Option<usize>],
    private_use: &'a [bool],
    mode: ApplyMode,
}

#[derive(Clone, Copy)]
struct ShapingMetrics {
    font_size: f32,
    cell_width: u32,
    cell_height: u32,
    ascent: f32,
}

impl ShapingMetrics {
    fn new(font_system: &FontSystem) -> Self {
        Self {
            font_size: font_system.font_size,
            cell_width: font_system.cell_width,
            cell_height: font_system.cell_height,
            ascent: font_system.ascent,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyMode {
    Preferred,
    Fallback,
    SystemColor,
    SystemText,
    SystemFit,
}

struct ApplyShapedState<'a> {
    has_glyph: &'a mut [bool],
    result: &'a mut Vec<ShapedGlyph>,
    partial: &'a mut BTreeMap<u16, PartialCluster>,
    rejected_oversized: bool,
}

struct PartialCluster {
    last_col: u16,
    glyphs: Vec<ShapedGlyph>,
}

fn row_text_and_col_map(cells: &[SmolStr]) -> (String, Vec<u16>) {
    let mut row_text = String::new();
    let mut col_map: Vec<u16> = Vec::new();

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

fn is_orphaned_emoji_component(ch: char) -> bool {
    matches!(
        GeneralCategory::for_char(ch),
        GeneralCategory::ModifierSymbol | GeneralCategory::ModifierLetter
    ) && EmojiComponent::for_char(ch)
}

fn preferred_fonts_for_cells(
    cells: &[SmolStr],
    attrs: &[CellAttrs],
    family_variants: &[FamilyVariants],
    final_font_index: usize,
    wants_color: &[bool],
    private_use: &[bool],
    nerd_symbol_font_index: Option<usize>,
) -> Vec<Option<usize>> {
    cells
        .iter()
        .enumerate()
        .map(|(col, _)| {
            families::preferred_font_for_cell(
                family_variants,
                final_font_index,
                attrs[col],
                wants_color[col],
                private_use[col],
                nerd_symbol_font_index,
            )
        })
        .collect()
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
                font_index: legacy::FONT_INDEX,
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
                font_index: drcs::FONT_INDEX,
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
                font_index: drcs::FONT_INDEX,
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

fn shape_with_font_fallback(
    font_system: &mut FontSystem,
    inputs: ShapeFallbackInputs<'_>,
    state: ShapeFallbackState<'_>,
) {
    let final_font_index = inputs.fonts.final_font_index();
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
    let preferred_fonts = (0..=final_font_index).map(|index| (index, None));
    if shape_with_font_pass(
        font_system,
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
        font_system,
        &inputs,
        &runs,
        ApplyMode::SystemColor,
        &mut apply_state,
    );
    if all_visible_cells_covered(inputs.cells, apply_state.has_glyph) {
        return;
    }
    let fallback_fonts = fallback_font_order(inputs.family_variants, final_font_index);
    if shape_with_font_pass(
        font_system,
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
        font_system,
        &inputs,
        &runs,
        ApplyMode::SystemText,
        &mut apply_state,
    );
    if inputs.fit_oversized
        && apply_state.rejected_oversized
        && !all_visible_cells_covered(inputs.cells, apply_state.has_glyph)
    {
        shape_with_system_fonts(
            font_system,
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

fn shape_with_font_pass(
    font_system: &mut FontSystem,
    inputs: &ShapeFallbackInputs<'_>,
    runs: &[Range<usize>],
    mode: ApplyMode,
    candidates: impl IntoIterator<Item = (usize, Option<FamilyVariants>)>,
    full_run_shapes: &mut HashMap<(usize, usize), Buffer>,
    state: &mut ApplyShapedState<'_>,
) -> bool {
    let preferred_pass = mode == ApplyMode::Preferred;
    let final_font_index = inputs.fonts.final_font_index();
    let metrics = ShapingMetrics::new(font_system);
    let mut styled_attempts = HashMap::new();
    for (font_idx, styled_family) in candidates {
        if preferred_pass
            && !font_is_useful_for_preferred_pass(
                font_idx,
                inputs.fonts,
                &font_system.final_font,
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
                styled_fallback_face(family, final_font_index, inputs.attrs[usize::from(first)])
                    == font_idx
                    && !all_visible_cells_covered(
                        &inputs.cells[columns.clone()],
                        &state.has_glyph[columns],
                    )
            })
        {
            continue;
        }

        let Some(font_candidate) =
            load_font_candidate(font_idx, inputs.fonts, &font_system.final_font)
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
                && styled_fallback_face(family, final_font_index, inputs.attrs[usize::from(first)])
                    != font_idx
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
                            Some(preferred) => preferred == font_idx,
                            None => loaded.is_color,
                        })
                    && may_supply_glyph(&shaper, cell)
            }) {
                continue;
            }
            let cache_key = (font_idx, run_index);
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
                    font_idx,
                    &shaper,
                    &mut font_system.plan_cache,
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
                font_idx,
                loaded,
                font_ref: &font_ref,
                output: &buffer,
                preferred: inputs.preferred,
                private_use: inputs.private_use,
                mode,
            };
            if apply_shaped_output(&shaped, state) {
                retry_uncovered_spans(
                    &mut font_system.plan_cache,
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
                shaped.font_idx,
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
    font_system: &mut FontSystem,
    inputs: &ShapeFallbackInputs<'_>,
    runs: &[Range<usize>],
    mode: ApplyMode,
    state: &mut ApplyShapedState<'_>,
) {
    if inputs.fonts.system.faces.is_empty() {
        return;
    }
    let metrics = ShapingMetrics::new(font_system);
    let color_only = mode == ApplyMode::SystemColor;
    let coverage = if font_system.fallback_revision == 0 {
        None
    } else {
        inputs.fonts.system.coverage.get()
    };
    let missing = &mut font_system.missing_system_coverage;
    missing.prepare(inputs.fonts.id, font_system.fallback_revision);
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
                        !missing.clusters.contains(&(cell.clone(), color_only))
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
        if font_system.fallback_revision == 0 {
            font_system.fallback_misses = font_system.fallback_misses.wrapping_add(1);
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
            if !face.published_at(font_system.fallback_revision) {
                // Reserve only the cells this face could supply. Other cells
                // in the run can still use or request later faces this frame.
                font_system.fallback_misses = font_system.fallback_misses.wrapping_add(1);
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
            let font_idx = inputs.fonts.system_font_index(index);
            eligible_columns.resize(inputs.cells.len(), false);
            for &col in &eligible {
                eligible_columns[col] = true;
            }
            for span in system_shaping_spans(col_map, &eligible_columns) {
                let Some(buffer) = shape_range(
                    inputs.row_text,
                    run.start + span.start..run.start + span.end,
                    font_idx,
                    &shaper,
                    &mut font_system.plan_cache,
                    Some(&segment),
                ) else {
                    continue;
                };
                apply_shaped_output(
                    &ApplyShapedInputs {
                        metrics,
                        cells: inputs.cells,
                        col_map: &col_map[span],
                        font_idx,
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

fn system_shaping_spans<'a>(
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

fn system_visible(cell: &str) -> bool {
    cell.chars().any(|ch| {
        !ch.is_whitespace() && !ch.is_control() && !DefaultIgnorableCodePoint::for_char(ch)
    })
}

fn cluster_covered(
    coverage: &IntSet<u32>,
    cell: &str,
) -> bool {
    adjacent_coverage(coverage, cell)
        || (cell.chars().nth(2).is_some() && recomposed_mark_coverage(coverage, cell))
}

fn codepoint_covered(
    coverage: &IntSet<u32>,
    codepoint: u32,
) -> bool {
    use harfrust::unicode::Decomposed;

    coverage.contains(codepoint)
        || match harfrust::unicode::decompose(codepoint) {
            Some(Decomposed::Singleton(a)) => codepoint_covered(coverage, a),
            Some(Decomposed::Pair(a, b)) => {
                codepoint_covered(coverage, a) && codepoint_covered(coverage, b)
            }
            None => false,
        }
}

fn adjacent_coverage(
    coverage: &IntSet<u32>,
    cell: &str,
) -> bool {
    let mut chars = cell.chars();
    while let Some(ch) = chars.next() {
        if DefaultIgnorableCodePoint::for_char(ch) || ch.is_control() {
            continue;
        }
        let mut composed = u32::from(ch);
        let mut lookahead = chars.clone();
        let mut found_composition = false;
        // Hangul can compose L + V + T without a glyph for the intermediate LV.
        while let Some(next) = lookahead.next() {
            let Some(pair) = harfrust::unicode::compose(composed, next.into()) else {
                break;
            };
            composed = pair;
            if coverage.contains(composed) {
                chars = lookahead.clone();
                found_composition = true;
            }
        }
        if !found_composition && !codepoint_covered(coverage, ch.into()) {
            return false;
        }
    }
    true
}

fn recomposed_mark_coverage(
    coverage: &IntSet<u32>,
    cell: &str,
) -> bool {
    use harfrust::unicode::combining_class;
    use harfrust::unicode::compose;

    let mut chars = cell.chars().peekable();
    let mut marks = Vec::new();
    while let Some(ch) = chars.next() {
        if DefaultIgnorableCodePoint::for_char(ch) || ch.is_control() {
            continue;
        }
        let mut starter = u32::from(ch);
        if combining_class(starter) == 0 {
            while let Some(mark) = chars.next_if(|&ch| combining_class(ch.into()) != 0) {
                let codepoint = u32::from(mark);
                marks.push((combining_class(codepoint), codepoint));
            }
            marks.sort_by_key(|&(class, _)| class);

            // Harfrust can compose with the starter across a retained mark
            // of lower combining class. A mark of the same class blocks it.
            let mut retained_class = 0;
            for (class, mark) in marks.drain(..) {
                if retained_class < class
                    && let Some(composed) = compose(starter, mark)
                    && coverage.contains(composed)
                {
                    starter = composed;
                } else if codepoint_covered(coverage, mark) {
                    retained_class = class;
                } else {
                    return false;
                }
            }
        }
        if !codepoint_covered(coverage, starter) {
            return false;
        }
    }
    true
}

fn shape_range(
    row_text: &str,
    range: Range<usize>,
    font_idx: usize,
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
        font_index: font_idx,
        direction,
        script,
    };
    let plan = plan_cache.entry(key).or_insert_with(|| {
        harfrust::ShapePlan::new(shaper, direction, script, buffer.language(), &[])
    });
    if let Err(err) = harfrust::shape(shaper, &mut buffer, ShapeOptions::new().plan(Some(plan))) {
        warn!("failed to shape row with font {font_idx}: {err}");
        return None;
    }
    Some(buffer)
}

fn fallback_font_order(
    families: &[FamilyVariants],
    final_font: usize,
) -> Vec<(usize, Option<FamilyVariants>)> {
    let mut order = Vec::new();
    let mut in_family = vec![false; final_font + 1];
    for family in families {
        let members = [
            Some(family.regular),
            family.bold,
            family.italic,
            family.bold_italic,
        ];
        let indices = members.into_iter().flatten();
        order.extend(indices.clone().map(|idx| (idx, Some(*family))));
        for index in indices {
            order.push((index, None));
            in_family[index] = true;
        }
    }
    order.extend(
        (0..=final_font)
            .filter(|&idx| !in_family[idx])
            .map(|idx| (idx, None)),
    );
    order
}

fn styled_fallback_face(
    family: FamilyVariants,
    final_font_index: usize,
    attrs: CellAttrs,
) -> usize {
    let (index, _, _) = families::pick_variant(
        std::slice::from_ref(&family),
        final_font_index,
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

fn script_runs(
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
fn cluster_ranges(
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

fn apply_shaped_output(
    inputs: &ApplyShapedInputs<'_>,
    state: &mut ApplyShapedState<'_>,
) -> bool {
    let mut overlaps_uncovered = false;
    let infos = inputs.output.glyph_infos();
    let positions = inputs.output.glyph_positions();
    let scale = inputs.metrics.font_size / inputs.loaded.units_per_em;

    for (glyphs, bytes) in cluster_ranges(infos, inputs.col_map.len()) {
        let Some(&col) = inputs.col_map.get(bytes.start) else {
            continue;
        };
        let max_col = inputs.col_map[bytes.end - 1];
        let covered = &mut state.has_glyph[usize::from(col)..=usize::from(max_col)];
        if covered.contains(&true) {
            overlaps_uncovered |= inputs.mode == ApplyMode::Fallback && covered.contains(&false);
            continue;
        }

        if inputs.mode == ApplyMode::Preferred {
            match inputs.preferred[col as usize] {
                Some(pref_idx) => {
                    if inputs.font_idx != pref_idx {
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
        let needs_color = inputs.mode == ApplyMode::SystemColor
            || (inputs.mode == ApplyMode::Preferred && inputs.preferred[col as usize].is_none());
        let fits_cell = matches!(
            inputs.mode,
            ApplyMode::SystemText | ApplyMode::SystemColor | ApplyMode::SystemFit
        );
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
                && (needs_color || fits_cell || !inputs.loaded.has_truetype_outlines)
                && crate::rasterize::has_standalone_color_glyph(inputs.font_ref, glyph_id);
            has_color_glyph |= color_glyph;
            if !inputs.loaded.has_truetype_outlines
                && inputs.cells[col as usize].as_str() != " "
                && !color_glyph
                && u32::from(glyph_id) != crate::charmap::charmap_lookup(inputs.font_ref, ' ')
            {
                missing_glyph = true;
                continue;
            }
            if fits_cell
                && !color_glyph
                && let Some([left, _, right, _]) =
                    outline_glyph_bounds(inputs.font_ref, glyph_id, scale)
            {
                ink_left = ink_left.min(x_offset + left);
                ink_right = ink_right.max(x_offset + right);
            }
            let y_offset = pos.y_offset as f32 * scale
                + symbol_cell_y_offset(
                    inputs.private_use[col as usize],
                    inputs.font_ref,
                    glyph_id,
                    scale,
                    inputs.metrics.cell_height,
                    inputs.metrics.ascent,
                );

            state.result.push(ShapedGlyph {
                glyph_id,
                font_index: inputs.font_idx,
                col,
                cells_wide,
                x_scale: 1.0,
                x_offset,
                x_advance,
                y_offset,
            });
        }
        let capacity = inputs.metrics.cell_width as f32 * f32::from(cells_wide);
        let oversized = fits_cell && ink_right - ink_left > capacity + 1.0;
        if inputs.mode == ApplyMode::SystemText && oversized && !has_color_glyph && !missing_glyph {
            state.rejected_oversized = true;
        }
        let rejected = if inputs.mode == ApplyMode::SystemFit {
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
            if fits_cell && !has_color_glyph && ink_left.is_finite() && ink_right.is_finite() {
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

fn all_visible_cells_covered(
    cells: &[SmolStr],
    has_glyph: &[bool],
) -> bool {
    has_glyph
        .iter()
        .enumerate()
        .all(|(i, &has)| has || cells[i] == " " || cells[i].is_empty())
}

fn font_is_useful_for_preferred_pass(
    font_idx: usize,
    fonts: &FontSet,
    final_font: &LoadedFont,
    preferred: &[Option<usize>],
    wants_color: &[bool],
    has_glyph: &[bool],
    cells: &[SmolStr],
) -> bool {
    preferred.iter().enumerate().any(|(col, preferred)| {
        if has_glyph[col] || cells[col] == " " || cells[col].is_empty() {
            return false;
        }

        match preferred {
            Some(preferred_idx) => *preferred_idx == font_idx,
            None if wants_color[col] => font_is_color_candidate(font_idx, fonts, final_font),
            None => false,
        }
    })
}

fn font_is_color_candidate(
    font_idx: usize,
    fonts: &FontSet,
    final_font: &LoadedFont,
) -> bool {
    fonts
        .faces
        .get(font_idx)
        .map(|font| font.is_color_hint)
        .unwrap_or(final_font.is_color)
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::loader::LazyFontFace;

    fn glyph_infos(clusters: impl Iterator<Item = u32>) -> Vec<GlyphInfo> {
        clusters
            .map(|cluster| {
                let mut info = GlyphInfo::default();
                info.cluster = cluster;
                info
            })
            .collect()
    }

    fn sorted_ranges(
        infos: &[GlyphInfo],
        len: usize,
    ) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
        let mut starts: Vec<_> = infos.iter().map(|info| info.cluster as usize).collect();
        starts.sort_unstable();
        starts.dedup();
        let mut next = 0;
        infos
            .chunk_by(|a, b| a.cluster == b.cluster)
            .map(move |group| {
                let first = next;
                next += group.len();
                let cluster = group[0].cluster as usize;
                let following = starts.partition_point(|&start| start <= cluster);
                let end = starts.get(following).copied().unwrap_or(len).min(len);
                (first..next, cluster..end)
            })
    }

    #[test]
    fn cluster_ranges_match_sorted_starts() {
        // Exhaust short runs, including repeated starts, gaps and direction
        // changes.
        for count in 0..=7 {
            for bits in 0..4_u32.pow(count) {
                let infos = glyph_infos((0..count).map(|i| ((bits >> (2 * i)) & 3) * 3));
                for len in [0, 6, 11] {
                    assert_eq!(
                        cluster_ranges(&infos, len).collect::<Vec<_>>(),
                        sorted_ranges(&infos, len).collect::<Vec<_>>(),
                        "{infos:?}, len={len}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "cargo test -p font41 --release bench_cluster_ranges -- --ignored --nocapture"]
    fn bench_cluster_ranges() {
        use std::hint::black_box;
        use std::time::Instant;

        fn median_ns(
            iterations: u32,
            run: impl Fn() -> usize,
        ) -> f64 {
            let mut samples = [0.; 7];
            for sample in &mut samples {
                let start = Instant::now();
                for _ in 0..iterations {
                    black_box(run());
                }
                *sample = start.elapsed().as_secs_f64() * 1e9 / f64::from(iterations);
            }
            samples.sort_by(f64::total_cmp);
            samples[3]
        }

        fn checksum(ranges: impl Iterator<Item = (Range<usize>, Range<usize>)>) -> usize {
            ranges.map(|(glyphs, bytes)| glyphs.end + bytes.end).sum()
        }

        for n in [8, 120, 512] {
            for (name, infos) in [
                ("ascending", glyph_infos(0..n)),
                ("descending", glyph_infos((0..n).rev())),
                ("repeated", glyph_infos((0..n).map(|i| i / 2 * 2))),
                ("reordered", glyph_infos((0..n).map(|i| i ^ 1))),
            ] {
                let iterations = 1_000_000 / n;
                let baseline = median_ns(iterations, || {
                    checksum(sorted_ranges(black_box(&infos), n as usize))
                });
                let candidate = median_ns(iterations, || {
                    checksum(cluster_ranges(black_box(&infos), n as usize))
                });
                eprintln!("{name} {n}: sorted {baseline:.1}, candidate {candidate:.1} ns/run");
            }
        }
    }

    #[test]
    fn blank_and_synthetic_rows_emit_only_defined_glyphs() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let blank = [SmolStr::default(), SmolStr::new(" ")];
        assert!(fonts.shape_row(&blank, &[CellAttrs::empty(); 2]).is_empty());

        let cells = [
            crate::encode_drcs_cell(1).unwrap(),
            SmolStr::new("\u{2588}"),
            SmolStr::new(" "),
        ];
        let glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
        assert_eq!(glyphs.len(), 1);
        assert_eq!(glyphs[0].col, 1);
        assert_eq!(glyphs[0].font_index, legacy::FONT_INDEX);
        assert_eq!(glyphs[0].glyph_id, 0x2588);
    }

    #[test]
    fn shaping_rejects_nonparallel_attributes_and_foregrounds() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let cells = ["H".into(), "i".into()];
        let attrs = [CellAttrs::empty(); 3];
        let foregrounds = [0; 3];

        for len in [1, 3] {
            assert!(fonts.shape_row(&cells, &attrs[..len]).is_empty());
            assert!(
                fonts
                    .shape_styled_row(&cells, &attrs[..2], Some(&foregrounds[..len]), None)
                    .is_empty()
            );
        }
        assert!(
            !fonts
                .shape_styled_row(&cells, &attrs[..2], Some(&foregrounds[..2]), None)
                .is_empty()
        );
    }

    #[test]
    fn shaping_accepts_the_last_u16_column_and_rejects_the_next() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let last_col = usize::from(u16::MAX);
        let mut cells = vec![SmolStr::default(); last_col + 1];
        let mut attrs = vec![CellAttrs::empty(); cells.len()];
        cells[last_col] = "H".into();

        let glyphs = fonts.shape_row(&cells, &attrs);
        assert_eq!(glyphs.len(), 1);
        assert_eq!(glyphs[0].col, u16::MAX);

        cells.push("i".into());
        attrs.push(CellAttrs::empty());
        assert!(fonts.shape_row_with_drcs(&cells, &attrs, None).is_empty());
    }

    #[test]
    fn system_font_coverage_accepts_hangul_composed_in_two_steps() {
        let jamo = "\u{1100}\u{1161}\u{11a8}";
        let mut coverage = IntSet::empty();
        coverage.insert(0xac01);
        coverage.insert(u32::from('a'));
        assert!(cluster_covered(&coverage, jamo));
        assert!(cluster_covered(&coverage, "\u{1100}\u{1161}\u{11a8}a"));
        assert!(!cluster_covered(&coverage, "\u{1100}\u{1161}"));
        assert!(!cluster_covered(&coverage, "\u{1100}\u{1161}\u{11a8}b"));

        coverage.remove(0xac01);
        coverage.insert(0xac00);
        coverage.insert(0x11a8);
        assert!(cluster_covered(&coverage, jamo));
    }

    #[test]
    fn system_font_coverage_can_compose_across_a_retained_mark() {
        let mut coverage = IntSet::empty();
        for ch in [
            'a', '\u{00e1}', '\u{0327}', '\u{0323}', '\u{0315}', '\u{0304}',
        ] {
            coverage.insert(ch.into());
        }
        assert!(cluster_covered(&coverage, "a\u{0327}\u{0301}"));
        assert!(cluster_covered(&coverage, "a\u{0323}\u{0301}"));
        assert!(cluster_covered(&coverage, "a\u{0315}\u{0301}"));
        assert!(!cluster_covered(&coverage, "a\u{0304}\u{0301}"));
        assert!(!cluster_covered(&coverage, "a\u{034f}\u{0301}"));

        coverage.remove('\u{0327}'.into());
        assert!(!cluster_covered(&coverage, "a\u{0327}\u{0301}"));
    }

    #[test]
    fn shaping_runs_split_at_a_script_change_between_cells() {
        let row = "a \u{05D0}\u{05B0}\u{05D1}";
        let columns = [0, 1, 2, 2, 2, 2, 3, 3];
        assert_eq!(
            script_runs(row, &columns, &[CellAttrs::empty(); 4], None),
            [0..2, 2..row.len()]
        );
    }

    #[test]
    fn missing_system_coverage_is_bounded_and_tracks_the_font_context() {
        let first = FontSetId::default();
        let second = FontSetId::default();
        let mut missing = MissingSystemCoverage::default();
        missing.prepare(first, 1);
        for i in 0..1025 {
            missing.record(&SmolStr::new(format!("a{i}")), false);
        }
        let key = (SmolStr::new("a1024"), false);
        assert_eq!(missing.clusters.len(), 1);
        assert!(missing.clusters.contains(&key));
        missing.prepare(first, 1);
        assert!(missing.clusters.contains(&key));
        missing.prepare(first, 2);
        assert!(missing.clusters.is_empty());
        missing.record(&key.0, key.1);
        missing.prepare(second, 2);
        assert!(missing.clusters.is_empty());
    }

    #[test]
    #[cfg(feature = "system-fonts")]
    fn system_font_coverage_misses_preserve_pending_and_monochrome_fallback() {
        let mut db = fontdb::Database::new();
        db.push_face_info(crate::tests::fixture_face("Installed", 0x0915, false));
        let pending = Arc::new(crate::loader::FontLoad::default());
        let faces = Arc::new(crate::loader::load_fonts_from_database(Arc::new(db), None));
        assert!(pending.fonts.set(faces).is_ok());
        let mut fonts = FontSystem::embedded(18.0, 1);
        fonts.pending_fonts = Some(pending);
        assert!(fonts.sync_loaded_fonts());

        let missed = SmolStr::new("\u{0915}\u{0917}");
        let text = SmolStr::new("\u{0915}\u{FE0F}");
        let cells = [
            missed.clone(),
            text.clone(),
            text.clone(),
            missed.clone(),
            SmolStr::new(" "),
            text.clone(),
            SmolStr::new("a"),
        ];
        let attrs = [CellAttrs::empty(); 7];
        fonts.shape_row(&cells, &attrs);
        assert!(fonts.missing_system_coverage.clusters.is_empty());
        fonts.fonts.system.flush();
        assert!(fonts.sync_loaded_fonts());

        let misses = fonts.fallback_misses();
        fonts.shape_row(&cells, &attrs);
        let pending = fonts.fallback_since(misses);
        let cached = &fonts.missing_system_coverage.clusters;
        assert!(cached.contains(&(missed.clone(), false)));
        assert!(cached.contains(&(text.clone(), true)));
        assert!(!cached.contains(&(text.clone(), false)));
        fonts.fonts.system.flush();
        assert!(fonts.sync_loaded_fonts());
        assert!(!pending.is_current(&fonts));

        for _ in 0..2 {
            let glyphs = fonts.shape_row(&cells, &attrs);
            for col in [0, 3] {
                let missing = glyphs.iter().find(|g| g.col == col).unwrap();
                assert_eq!(missing.font_index, crate::rasterize::MISSING_FONT_INDEX);
            }
            for col in [1, 2, 5] {
                let shaped = glyphs.iter().find(|g| g.col == col).unwrap();
                assert_eq!(shaped.font_index, 1);
                assert_eq!(shaped.cells_wide, 1);
            }
            let latin = glyphs.iter().find(|g| g.col == 6).unwrap();
            assert_eq!(latin.font_index, 0);
        }
    }

    #[test]
    #[cfg(feature = "system-fonts")]
    fn a_ligature_cannot_take_cells_from_another_face_or_foreground() {
        let mut fonts = FontSystem::new(Some("Noto Serif".into()), 18.0, 1);
        fonts.pending_fonts.as_ref().unwrap().fonts.wait();
        assert!(fonts.sync_loaded_fonts());
        let cells = [SmolStr::new("f"), SmolStr::new("i")];
        let plain = [CellAttrs::empty(); 2];
        for (attrs, colors) in [
            ([CellAttrs::empty(), CellAttrs::ITALIC], None),
            (plain, Some([0xff0000, 0x0000ff])),
        ] {
            let split = fonts.shape_styled_row(
                &cells,
                &attrs,
                colors.as_ref().map(<[_; 2]>::as_slice),
                None,
            );
            assert!(split.iter().any(|glyph| glyph.col == 0));
            assert!(split.iter().any(|glyph| glyph.col == 1));
            assert!(split.iter().all(|glyph| glyph.cells_wide == 1));
        }
    }

    #[test]
    fn orphaned_emoji_component_requires_component_and_modifier_category() {
        assert!(is_orphaned_emoji_component('\u{1F3FB}'));
        assert!(!is_orphaned_emoji_component('7'));
        assert!(!is_orphaned_emoji_component('A'));
    }

    #[test]
    fn mixed_color_font_falls_back_for_unsupported_cff_outlines() {
        // This face has a CFF outline for A, an SVG record for S, and a blank
        // space.
        let mixed = include_bytes!("../resources/fonts/mixed-cff-svg-test.otf");
        let mut fonts = FontSystem::embedded(18.0, 1);
        fonts.pending_fonts = None;
        fonts.fonts = Arc::new(crate::loader::FontSet {
            faces: vec![Arc::new(LazyFontFace::new(
                fontdb::Source::Binary(Arc::new(mixed)),
                0,
                false,
                false,
                false,
                false,
            ))],
            families: vec![FamilyVariants {
                regular: 0,
                bold: None,
                italic: None,
                bold_italic: None,
            }],
            ..Default::default()
        });
        let cells = ["A", " ", "S"].map(SmolStr::new);
        let glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
        let letter = glyphs.iter().find(|glyph| glyph.col == 0).unwrap();
        let color = glyphs.iter().find(|glyph| glyph.col == 2).unwrap();
        assert_eq!(letter.font_index, 1);
        assert_eq!(color.font_index, 0);
        assert!(
            fonts
                .rasterize_glyph(
                    letter.font_index,
                    letter.glyph_id,
                    u32::from(letter.cells_wide)
                )
                .width
                > 0
        );
        assert!(
            fonts
                .rasterize_glyph(
                    color.font_index,
                    color.glyph_id,
                    u32::from(color.cells_wide)
                )
                .is_color
        );
        assert!(glyphs.iter().filter(|glyph| glyph.col == 1).all(|glyph| {
            fonts
                .rasterize_glyph(
                    glyph.font_index,
                    glyph.glyph_id,
                    u32::from(glyph.cells_wide),
                )
                .width
                == 0
        }));
    }

    #[test]
    fn fallback_retries_uncovered_cells_of_an_overlapping_ligature() {
        let fixture = include_bytes!("../resources/fonts/fallback-ligature-test.ttc");
        let mut fonts = FontSystem::embedded(18.0, 1);
        fonts.pending_fonts = None;
        fonts.fonts = Arc::new(crate::loader::FontSet {
            faces: (0..2)
                .map(|index| {
                    Arc::new(LazyFontFace::new(
                        fontdb::Source::Binary(Arc::new(fixture)),
                        index,
                        false,
                        false,
                        false,
                        false,
                    ))
                })
                .collect(),
            families: vec![FamilyVariants {
                regular: 0,
                bold: None,
                italic: None,
                bold_italic: None,
            }],
            ..Default::default()
        });
        let cells = ["f", "i", "i"].map(SmolStr::new);
        let glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
        assert_eq!(
            glyphs
                .iter()
                .map(|glyph| (
                    glyph.col,
                    glyph.cells_wide,
                    glyph.font_index,
                    glyph.glyph_id
                ))
                .collect::<Vec<_>>(),
            [(0, 1, 0, 1), (1, 2, 1, 3)]
        );

        Arc::get_mut(&mut fonts.fonts).unwrap().families[0].regular = 1;
        let glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
        assert_eq!(glyphs.len(), 1);
        let glyph = &glyphs[0];
        assert_eq!(
            (
                glyph.col,
                glyph.cells_wide,
                glyph.font_index,
                glyph.glyph_id
            ),
            (0, 3, 1, 4)
        );
    }

    #[test]
    fn fallback_family_loads_only_the_matching_bold_italic_face() {
        let mut fonts = FontSystem::embedded(18.0, 1);
        let fallback_faces =
            [(false, false), (true, false), (false, true), (true, true)].map(|(bold, italic)| {
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(Arc::new(crate::FAIRFAX_HD)),
                    0,
                    false,
                    false,
                    bold,
                    italic,
                ))
            });
        let absent = Arc::new(LazyFontFace::new(
            fontdb::Source::Binary(Arc::new(Vec::<u8>::new())),
            0,
            false,
            false,
            false,
            false,
        ));
        let faces = FontSet {
            faces: std::iter::once(absent)
                .chain(fallback_faces.iter().cloned())
                .collect(),
            families: vec![
                FamilyVariants {
                    regular: 0,
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
                FamilyVariants {
                    regular: 1,
                    bold: Some(2),
                    italic: Some(3),
                    bold_italic: Some(4),
                },
            ],
            ..Default::default()
        };
        let cells = [SmolStr::new("A")];
        let mut glyphs = Vec::new();
        shape_with_font_fallback(
            &mut fonts,
            ShapeFallbackInputs {
                cells: &cells,
                row_text: "A",
                col_map: &[0],
                fonts: &faces,
                family_variants: &faces.families,
                preferred: &[Some(0)],
                wants_color: &[false],
                private_use: &[false],
                attrs: &[CellAttrs::BOLD | CellAttrs::ITALIC],
                foregrounds: None,
                fit_oversized: true,
            },
            ShapeFallbackState {
                has_glyph: &mut [false],
                result: &mut glyphs,
            },
        );
        assert_eq!(glyphs.len(), 1);
        assert_eq!(glyphs[0].font_index, 4);
        assert_eq!(
            fallback_faces.map(|face| face.load_attempted()),
            [false, false, false, true]
        );
    }

    #[test]
    fn unsupported_cluster_does_not_retry_the_selected_fallback_with_unchanged_coverage() {
        let fixture = include_bytes!("../resources/fonts/fallback-ligature-test.ttc");
        let mut fonts = FontSystem::embedded(18.0, 1);
        let faces = FontSet {
            faces: vec![Arc::new(LazyFontFace::new(
                fontdb::Source::Binary(Arc::new(fixture)),
                0,
                false,
                false,
                false,
                false,
            ))],
            families: vec![FamilyVariants {
                regular: 0,
                bold: None,
                italic: None,
                bold_italic: None,
            }],
            ..Default::default()
        };
        let cells = [SmolStr::new("\u{0378}")];
        let (row_text, col_map) = row_text_and_col_map(&cells);
        let inputs = ShapeFallbackInputs {
            cells: &cells,
            row_text: &row_text,
            col_map: &col_map,
            fonts: &faces,
            family_variants: &faces.families,
            preferred: &[Some(0)],
            wants_color: &[false],
            private_use: &[false],
            attrs: &[CellAttrs::empty()],
            foregrounds: None,
            fit_oversized: true,
        };
        let mut state = ApplyShapedState {
            has_glyph: &mut [false],
            result: &mut Vec::new(),
            partial: &mut BTreeMap::new(),
            rejected_oversized: false,
        };
        let runs = script_runs(&row_text, &col_map, inputs.attrs, None);
        let mut full_run_shapes = HashMap::new();
        assert!(!shape_with_font_pass(
            &mut fonts,
            &inputs,
            &runs,
            ApplyMode::Fallback,
            fallback_font_order(&faces.families, faces.final_font_index()),
            &mut full_run_shapes,
            &mut state,
        ));
        assert!(!state.has_glyph[0]);
        // The unrestricted attempt would have consumed this buffer.
        assert!(full_run_shapes.contains_key(&(0, 0)));
    }

    #[test]
    fn unrestricted_fallback_preserves_the_glyphs_of_the_preferred_shape() {
        let mut fonts = FontSystem::embedded(18.0, 1);
        let cells = [
            SmolStr::new("A"),
            SmolStr::new("e\u{0301}"),
            SmolStr::new("V"),
        ];
        let (row_text, col_map) = row_text_and_col_map(&cells);
        let mut shape = |preferred: [Option<usize>; 3]| {
            let mut result = Vec::new();
            let mut covered = [false; 3];
            shape_with_font_fallback(
                &mut fonts,
                ShapeFallbackInputs {
                    cells: &cells,
                    row_text: &row_text,
                    col_map: &col_map,
                    fonts: &FontSet::default(),
                    preferred: &preferred,
                    wants_color: &[false; 3],
                    private_use: &[false; 3],
                    attrs: &[CellAttrs::empty(); 3],
                    foregrounds: None,
                    fit_oversized: true,
                    family_variants: &[],
                },
                ShapeFallbackState {
                    has_glyph: &mut covered,
                    result: &mut result,
                },
            );
            result.sort_by_key(|glyph| glyph.col);
            (
                covered,
                result
                    .into_iter()
                    .map(|glyph| (glyph.col, glyph.glyph_id, glyph.x_offset, glyph.x_advance))
                    .collect::<Vec<_>>(),
            )
        };
        let preferred = shape([Some(0); 3]);
        assert_eq!(preferred.0, [true; 3]);
        // The middle cell's preferred face is unavailable, so only the
        // unrestricted pass can claim it.
        assert_eq!(shape([Some(0), Some(1), Some(0)]), preferred);
    }
}

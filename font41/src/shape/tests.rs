use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use harfrust::GlyphInfo;

use super::apply::ApplyMode;
use super::apply::ApplyShapedState;
use super::fallback::fallback_font_order;
use super::fallback::shape_with_font_pass;
use super::runs::cluster_ranges;
use super::runs::is_orphaned_emoji_component;
use super::runs::script_runs;
use super::*;
use crate::FontSystem;
use crate::families::FamilyVariants;
use crate::loader::FontSet;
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
    assert_eq!(glyphs[0].font_id, FontId::CellGraphic);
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
fn shaping_runs_split_at_a_script_change_between_cells() {
    let row = "a \u{05D0}\u{05B0}\u{05D1}";
    let columns = [0, 1, 2, 2, 2, 2, 3, 3];
    assert_eq!(
        script_runs(row, &columns, &[CellAttrs::empty(); 4], None),
        [0..2, 2..row.len()]
    );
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
    fonts.discovery.pending_fonts = Some(pending);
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
    assert!(fonts.shape_cache.missing_system_coverage.is_empty());
    fonts.snapshot.fonts.system.flush();
    assert!(fonts.sync_loaded_fonts());

    let misses = fonts.fallback_misses();
    fonts.shape_row(&cells, &attrs);
    let pending = fonts.fallback_since(misses);
    let cached = &fonts.shape_cache.missing_system_coverage;
    assert!(cached.contains(&missed, false));
    assert!(cached.contains(&text, true));
    assert!(!cached.contains(&text, false));
    fonts.snapshot.fonts.system.flush();
    assert!(fonts.sync_loaded_fonts());
    assert!(!pending.is_current(&fonts));

    for _ in 0..2 {
        let glyphs = fonts.shape_row(&cells, &attrs);
        for col in [0, 3] {
            let missing = glyphs.iter().find(|g| g.col == col).unwrap();
            assert_eq!(missing.font_id, crate::FontId::Missing);
        }
        for col in [1, 2, 5] {
            let shaped = glyphs.iter().find(|g| g.col == col).unwrap();
            assert_eq!(shaped.font_id, FontId::System(0));
            assert_eq!(shaped.cells_wide, 1);
        }
        let latin = glyphs.iter().find(|g| g.col == 6).unwrap();
        assert_eq!(latin.font_id, FontId::EmbeddedFallback);
    }
}

#[test]
#[cfg(feature = "system-fonts")]
fn a_ligature_cannot_take_cells_from_another_face_or_foreground() {
    let mut fonts = FontSystem::new(Some("Noto Serif".into()), 18.0, 1);
    if let Some(pending) = fonts.discovery.pending_fonts.as_ref() {
        pending.fonts.wait();
        assert!(fonts.sync_loaded_fonts());
    }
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
    let mixed = include_bytes!("../../resources/fonts/mixed-cff-svg-test.otf");
    let mut fonts = FontSystem::embedded(18.0, 1);
    fonts.discovery.pending_fonts = None;
    fonts.snapshot.fonts = Arc::new(crate::loader::FontSet {
        faces: vec![Arc::new(LazyFontFace::new(
            fontdb::Source::Binary(Arc::new(mixed)),
            0,
            false,
            false,
            false,
            false,
        ))],
        families: vec![FamilyVariants {
            regular: FontId::Face(0),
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
    assert_eq!(letter.font_id, FontId::EmbeddedFallback);
    assert_eq!(color.font_id, FontId::Face(0));
    assert!(
        crate::GlyphRasterRequest::unscaled(letter, [0; 3])
            .rasterize(&fonts)
            .width
            > 0
    );
    assert!(
        crate::GlyphRasterRequest::unscaled(color, [0; 3])
            .rasterize(&fonts)
            .is_color
    );
    assert!(glyphs.iter().filter(|glyph| glyph.col == 1).all(|glyph| {
        crate::GlyphRasterRequest::unscaled(glyph, [0; 3])
            .rasterize(&fonts)
            .width
            == 0
    }));
}

#[test]
fn fallback_retries_uncovered_cells_of_an_overlapping_ligature() {
    let fixture = include_bytes!("../../resources/fonts/fallback-ligature-test.ttc");
    let mut fonts = FontSystem::embedded(18.0, 1);
    fonts.discovery.pending_fonts = None;
    fonts.snapshot.fonts = Arc::new(crate::loader::FontSet {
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
            regular: FontId::Face(0),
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
            .map(|glyph| (glyph.col, glyph.cells_wide, glyph.font_id, glyph.glyph_id))
            .collect::<Vec<_>>(),
        [(0, 1, FontId::Face(0), 1), (1, 2, FontId::Face(1), 3)]
    );

    Arc::get_mut(&mut fonts.snapshot.fonts).unwrap().families[0].regular = FontId::Face(1);
    let glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
    assert_eq!(glyphs.len(), 1);
    let glyph = &glyphs[0];
    assert_eq!(
        (glyph.col, glyph.cells_wide, glyph.font_id, glyph.glyph_id),
        (0, 3, FontId::Face(1), 4)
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
                regular: FontId::Face(0),
                bold: None,
                italic: None,
                bold_italic: None,
            },
            FamilyVariants {
                regular: FontId::Face(1),
                bold: Some(FontId::Face(2)),
                italic: Some(FontId::Face(3)),
                bold_italic: Some(FontId::Face(4)),
            },
        ],
        ..Default::default()
    };
    fonts.snapshot.fonts = Arc::new(faces);
    let glyphs = fonts.shape_row(&["A".into()], &[CellAttrs::BOLD | CellAttrs::ITALIC]);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(glyphs[0].font_id, FontId::Face(4));
    assert_eq!(
        fallback_faces.map(|face| face.load_attempted()),
        [false, false, false, true]
    );
}

#[test]
fn unsupported_cluster_does_not_retry_the_selected_fallback_with_unchanged_coverage() {
    let fixture = include_bytes!("../../resources/fonts/fallback-ligature-test.ttc");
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
            regular: FontId::Face(0),
            bold: None,
            italic: None,
            bold_italic: None,
        }],
        ..Default::default()
    };
    let cells = [SmolStr::new("\u{0378}")];
    let mut row_text = String::new();
    let mut col_map = Vec::new();
    row_text_and_col_map(&cells, &mut row_text, &mut col_map);
    let inputs = ShapeFallbackInputs {
        cells: &cells,
        row_text: &row_text,
        col_map: &col_map,
        fonts: &faces,
        final_font: &fonts.snapshot.final_font,
        metrics: fonts.display.shaping_metrics(),
        preferred: &[Some(FontId::Face(0))],
        wants_color: &[false],
        private_use: &[false],
        attrs: &[CellAttrs::empty()],
        foregrounds: None,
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
        &mut fonts.shape_cache.plan_cache,
        &inputs,
        &runs,
        ApplyMode::Fallback,
        fallback_font_order(&faces),
        &mut full_run_shapes,
        &mut state,
    ));
    assert!(!state.has_glyph[0]);
    // The unrestricted attempt would have consumed this buffer.
    assert!(full_run_shapes.contains_key(&(FontId::Face(0), 0)));
}

#[test]
fn unrestricted_fallback_preserves_the_glyphs_of_the_preferred_shape() {
    let mut fonts = FontSystem::embedded(18.0, 1);
    let cells = [
        SmolStr::new("A"),
        SmolStr::new("e\u{0301}"),
        SmolStr::new("V"),
    ];
    let mut row_text = String::new();
    let mut col_map = Vec::new();
    row_text_and_col_map(&cells, &mut row_text, &mut col_map);
    let mut shape = |preferred: [Option<FontId>; 3]| {
        let mut result = Vec::new();
        let mut covered = [false; 3];
        shape_with_font_fallback(
            &mut fonts.shape_cache,
            0,
            &mut 0,
            ShapeFallbackInputs {
                cells: &cells,
                row_text: &row_text,
                col_map: &col_map,
                fonts: &FontSet::default(),
                final_font: &fonts.snapshot.final_font,
                metrics: fonts.display.shaping_metrics(),
                preferred: &preferred,
                wants_color: &[false; 3],
                private_use: &[false; 3],
                attrs: &[CellAttrs::empty(); 3],
                foregrounds: None,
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
    let embedded = Some(FontId::EmbeddedFallback);
    let preferred = shape([embedded; 3]);
    assert_eq!(preferred.0, [true; 3]);
    // The middle cell's preferred face is unavailable, so only the
    // unrestricted pass can claim it.
    assert_eq!(
        shape([embedded, Some(FontId::Face(0)), embedded]),
        preferred
    );
}

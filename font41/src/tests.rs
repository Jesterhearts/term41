use super::*;
use crate::families::FamilyVariants;
use crate::families::NERD_SYMBOL_FAMILY;
use crate::families::NERD_SYMBOL_FAMILY_MONO;
use crate::families::cluster_has_private_use;
use crate::families::cluster_prefers_color;
use crate::families::nerd_symbol_family_priority;
use crate::families::preferred_font_for_cell;
use crate::metrics::ScaledCellMetrics;
use crate::metrics::aggregate_cell_metrics;
use crate::shape::cell_centering_y_offset;
use crate::shape::glyph_cells_wide;

fn face_info(
    families: &[&str],
    weight: fontdb::Weight,
    style: fontdb::Style,
) -> fontdb::FaceInfo {
    fontdb::FaceInfo {
        id: fontdb::ID::dummy(),
        source: fontdb::Source::Binary(Arc::new(Vec::<u8>::new())),
        index: 0,
        families: families
            .iter()
            .map(|family| (family.to_string(), fontdb::Language::English_UnitedStates))
            .collect(),
        post_script_name: families.first().copied().unwrap_or("TestFont").to_string(),
        style,
        weight,
        stretch: fontdb::Stretch::Normal,
        monospaced: true,
    }
}

/// All shaped glyphs for visible characters must rasterize to non-empty
/// bitmaps, including ligature replacement glyphs that may be nested
/// composites (composite referencing another composite).
#[test]
fn shaped_glyphs_rasterize() {
    let mut fs = FontSystem::new(None, 18.0, 4);

    for text in [
        ":: ",
        "a::b ",
        "Hello ",
        "123! ",
        "caf\u{e9} ",
        ":: ",
        "Hello ",
    ] {
        let cells: Vec<SmolStr> = text
            .chars()
            .map(|c| {
                let mut buf = [0u8; 4];
                SmolStr::new_inline(c.encode_utf8(&mut buf))
            })
            .collect();
        let attrs = vec![CellAttrs::default(); cells.len()];
        let shaped = fs.shape_row(&cells, &attrs);
        for (col, cell) in cells.iter().enumerate() {
            if cell == " " {
                continue;
            }
            assert!(
                shaped.iter().any(|glyph| {
                    let start = glyph.col as usize;
                    (start..start + glyph.cells_wide as usize).contains(&col)
                }),
                "cell {col} ({cell:?}) in {text:?} must have a shaped glyph",
            );
        }
        for sg in &shaped {
            let cell = &cells[sg.col as usize];
            if cell == " " {
                continue;
            }
            assert_ne!(sg.font_id, FontId::Missing, "{cell:?} in {text:?}");
            let raster = GlyphRasterRequest::unscaled(sg, [0; 3]).rasterize(&fs);
            assert!(
                raster.ink_rows().is_some(),
                "glyph {} for {cell:?} at col {} in {text:?} has no ink in {}x{} bitmap",
                sg.glyph_id,
                sg.col,
                raster.width,
                raster.height,
            );
        }
    }
}

#[test]
fn double_width_outline_has_independent_coverage_at_each_output_pixel() {
    let mut fonts = FontSystem::new(None, 16.0, 4);
    let glyph = fonts
        .shape_row(&["O".into()], &[CellAttrs::empty()])
        .remove(0);
    let rasterize = |layout_scale| {
        GlyphRasterRequest {
            raster_scale: layout_scale,
            ..GlyphRasterRequest::unscaled(&glyph, [0; 3])
        }
        .rasterize(&fonts)
    };
    let normal = rasterize([1.0; 2]);
    let wide = rasterize([2.0, 1.0]);
    assert!(wide.width > normal.width);
    assert_eq!(
        (wide.height, wide.bearing_y),
        (normal.height, normal.bearing_y)
    );
    let rows = wide.bitmap.chunks_exact(wide.width as usize * 4);
    for phase in [0, 4] {
        assert!(rows.clone().any(|row| {
            row[phase..]
                .as_chunks::<8>()
                .0
                .iter()
                .any(|pair| pair[3] != pair[7])
        }));
    }
}

#[test]
fn ready_fonts_wait_for_sync_and_do_not_change_other_instances() {
    let mut first = FontSystem::new(None, 18.0, 1);
    let mut second = FontSystem::new(None, 18.0, 1);
    let pending = Arc::new(loader::FontLoad::default());
    first.discovery.pending_fonts = Some(pending.clone());
    second.discovery.pending_fonts = None;
    let cells = [SmolStr::new("A")];
    let attrs = [CellAttrs::default()];
    let original = first.shape_row(&cells, &attrs).remove(0);
    let request = GlyphRasterRequest::unscaled(&original, [0; 3]);
    let raster = request.rasterize(&first);
    let dimensions = (first.display.cell_width, first.display.cell_height);
    let generation = first.font_generation();
    first.ambiguous_columns("\u{2026}", CellAttrs::empty());
    assert!(!first.shape_cache.width_cache.is_empty());

    let fonts = Arc::new(loader::FontSet {
        faces: vec![Arc::new(loader::LazyFontFace::new(
            fontdb::Source::Binary(Arc::new(FAIRFAX_HD)),
            0,
            false,
            false,
            true,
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
    assert!(pending.fonts.set(fonts).is_ok());

    let before_sync = first.shape_row(&cells, &attrs).remove(0);
    assert_eq!(before_sync.font_id, original.font_id);
    assert_eq!(first.font_generation(), generation);
    assert_eq!(request.rasterize(&first).bitmap, raster.bitmap);
    assert!(!first.font_is_bold(FontId::Face(0)));

    assert!(first.sync_loaded_fonts());
    assert_ne!(first.font_generation(), generation);
    assert_eq!(
        (first.display.cell_width, first.display.cell_height),
        dimensions
    );
    assert!(first.shape_cache.width_cache.is_empty());
    let after_sync = first.shape_row(&cells, &attrs).remove(0);
    assert_eq!(after_sync.font_id, FontId::Face(0));
    assert!(first.font_is_bold(after_sync.font_id));
    assert!(!first.sync_loaded_fonts());
    assert_eq!(second.font_generation(), generation);
    assert!(!second.font_is_bold(FontId::Face(0)));
    assert_eq!(
        second.shape_row(&cells, &attrs)[0].font_id,
        original.font_id
    );
}

#[test]
fn equal_local_generations_can_have_different_rasters() {
    let mut first = FontSystem::new(None, 18.0, 1);
    let mut second = FontSystem::new(None, 18.0, 1);
    assert!(first.raster_context() == second.raster_context());
    second.snapshot.fonts = Arc::new(loader::FontSet::default());
    assert_eq!(first.font_generation(), second.font_generation());
    assert!(first.raster_context() != second.raster_context());

    let mut fork = first.fork();
    first.set_scale_factor(1.0001);
    fork.set_scale_factor(1.0002);
    assert_eq!(first.font_generation(), fork.font_generation());
    assert_eq!(first.cell_width(), fork.cell_width());
    assert!(first.raster_context() != fork.raster_context());
}

#[test]
fn reload_updates_font_and_raster_caches_at_the_same_grid_dimensions() {
    let mut fonts = FontSystem::embedded(18.0, 1);
    fonts.set_scale_factor(1.25);
    let dimensions = (fonts.cell_width(), fonts.cell_height());
    let generation = fonts.font_generation();
    let original_context = fonts.raster_context();
    let ascent = fonts.baseline_offset();
    fonts.ambiguous_columns("\u{2026}", CellAttrs::empty());
    assert!(!fonts.shape_cache.width_cache.is_empty());
    assert!(!fonts.shape_cache.plan_cache.is_empty());
    let widths = fonts.grapheme_widths();

    fonts.reload(None, 17.9999, 1);
    assert_eq!((fonts.cell_width(), fonts.cell_height()), dimensions);
    assert!(fonts.baseline_offset() < ascent);
    assert_ne!(fonts.font_generation(), generation);
    assert!(fonts.raster_context() != original_context);
    assert!(fonts.shape_cache.width_cache.is_empty());
    assert!(fonts.shape_cache.plan_cache.is_empty());
    assert!(!widths.matches(&fonts));
    assert_eq!(fonts.display.font_size, 17.9999 * 1.25);

    let generation = fonts.font_generation();
    let context = fonts.raster_context();
    fonts.reload(None, 17.9999, u32::MAX);
    assert_eq!((fonts.cell_width(), fonts.cell_height()), dimensions);
    assert_ne!(fonts.font_generation(), generation);
    assert!(fonts.raster_context() != context);
    assert_eq!(fonts.display.supersample, 8);
}

#[test]
fn invalid_font_sizes_and_dpi_scales_leave_metrics_intact() {
    let mut fonts = FontSystem::embedded(f32::NAN, 2);
    assert!(fonts.raster_context() == FontSystem::embedded(DEFAULT_FONT_SIZE, 2).raster_context());
    fonts.set_scale_factor(2.0);
    let generation = fonts.font_generation();
    let context = fonts.raster_context();
    for invalid in [0.0, -1.0, f32::INFINITY, f32::NAN, f32::MAX] {
        fonts.set_scale_factor(invalid);
        fonts.reload(None, invalid, 8);
        assert_eq!(fonts.font_generation(), generation);
        assert!(fonts.raster_context() == context);
    }
    fonts.reload(None, 16.0, 2);
    assert!(fonts.raster_context() == FontSystem::embedded(32.0, 2).raster_context());
}

#[test]
fn fork_shares_font_loading_but_installs_at_independent_boundaries() {
    let mut first = FontSystem::new(None, 18.0, 1);
    let pending = Arc::new(loader::FontLoad::default());
    first.discovery.pending_fonts = Some(pending.clone());
    let mut second = first.fork();
    assert!(Arc::ptr_eq(
        first.discovery.pending_fonts.as_ref().unwrap(),
        second.discovery.pending_fonts.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &first.snapshot.final_font,
        &second.snapshot.final_font
    ));
    let loaded = Arc::new(loader::FontSet::default());
    assert!(pending.fonts.set(loaded.clone()).is_ok());
    assert!(first.sync_loaded_fonts());
    assert_ne!(first.font_generation(), second.font_generation());
    assert!(second.sync_loaded_fonts());
    assert_eq!(first.font_generation(), second.font_generation());
    assert!(Arc::ptr_eq(&first.snapshot.fonts, &second.snapshot.fonts));
    assert!(Arc::ptr_eq(&loaded, &second.snapshot.fonts));

    let original_metrics = (first.display.cell_width, first.display.cell_height);
    let original_generation = second.font_generation();
    second.set_scale_factor(0.99999);
    assert_eq!(
        (second.display.cell_width, second.display.cell_height),
        original_metrics
    );
    assert_ne!(second.font_generation(), original_generation);
    let scaled_generation = second.font_generation();
    second.set_scale_factor(0.99999);
    assert_eq!(second.font_generation(), scaled_generation);
    second.set_scale_factor(2.0);
    assert_eq!(
        (first.display.cell_width, first.display.cell_height),
        original_metrics
    );
    assert_ne!(
        (second.display.cell_width, second.display.cell_height),
        original_metrics
    );
}

#[test]
fn drcs_contexts_are_isolated_between_calls() {
    let mut fonts = FontSystem::new(None, 18.0, 1);
    let geometry = DrcsGeometryClass::Col80Line24;
    let glyph_map = |pixels| {
        Arc::new(
            [(
                (geometry, 0),
                DrcsGlyphDef {
                    glyph_id: 0,
                    width: 2,
                    height: 2,
                    pixels,
                    full_cell: true,
                },
            )]
            .into_iter()
            .collect(),
        )
    };
    let first = glyph_map(vec![255, 0, 0, 0]);
    let second = glyph_map(vec![0, 0, 0, 255]);
    let cells = [encode_drcs_cell(0).unwrap()];
    let attrs = [CellAttrs::default()];
    let render = |fonts: &mut FontSystem, glyphs| {
        let context = Some(DrcsContext { geometry, glyphs });
        let glyph = fonts.shape_row_with_drcs(&cells, &attrs, context).remove(0);
        GlyphRasterRequest {
            drcs: context,
            ..GlyphRasterRequest::unscaled(&glyph, [0; 3])
        }
        .rasterize(fonts)
        .bitmap
    };
    let first_pixels = render(&mut fonts, &first);
    let second_pixels = render(&mut fonts, &second);
    assert_ne!(first_pixels, second_pixels);
    assert_eq!(render(&mut fonts, &first), first_pixels);
    assert!(
        GlyphRasterRequest {
            font_id: FontId::Drcs,
            glyph_id: 0,
            cells_wide: 1,
            synthetic_bold: false,
            drcs: None,
            foreground: [0; 3],
            x_scale: 1.0,
            raster_scale: [1.0; 2],
        }
        .rasterize(&fonts)
        .bitmap
        .is_empty()
    );
}

#[test]
fn glyph_cells_wide_uses_consumed_columns_and_continuations() {
    let trailing = vec![
        SmolStr::new("👩\u{200D}💻"),
        SmolStr::default(),
        SmolStr::new(" "),
    ];
    assert_eq!(glyph_cells_wide(&trailing, 0, 0), 2);

    let followed = vec![
        SmolStr::new("👩\u{200D}💻"),
        SmolStr::default(),
        SmolStr::new("X"),
    ];
    assert_eq!(glyph_cells_wide(&followed, 0, 0), 2);

    let ligature = vec![SmolStr::new("🇺"), SmolStr::new("🇸"), SmolStr::new(" ")];
    assert_eq!(glyph_cells_wide(&ligature, 0, 1), 2);
}

#[test]
fn nerd_font_private_use_symbols_stay_on_text_fallback_path() {
    assert!(!cluster_prefers_color("\u{e0b0}"));
    assert!(!cluster_prefers_color("\u{f000}"));
    assert!(!cluster_prefers_color("\u{f0001}"));
    assert!(cluster_has_private_use("\u{e0b0}"));
    assert!(cluster_has_private_use("\u{f000}"));
    assert!(cluster_has_private_use("\u{f0001}"));
    assert!(cluster_has_private_use("\u{10fffd}"));
    assert!(!cluster_has_private_use("H"));
}

#[test]
fn color_preference_uses_emoji_presentation_property() {
    assert!(cluster_prefers_color("😀"));
    assert!(!cluster_prefers_color("♻"));
    assert!(cluster_prefers_color("♻\u{FE0F}"));
    assert!(cluster_prefers_color("\u{231A}"));
    assert!(!cluster_prefers_color("\u{231A}\u{FE0E}"));
    assert!(cluster_prefers_color("\u{231A}\u{FE0F}"));
}

#[test]
fn private_use_cells_prefer_symbol_font_before_primary_text_font() {
    let families = [FamilyVariants {
        regular: FontId::Face(1),
        bold: Some(FontId::Face(2)),
        italic: None,
        bold_italic: None,
    }];

    assert_eq!(
        preferred_font_for_cell(
            &families,
            CellAttrs::default(),
            false,
            true,
            Some(FontId::Face(8))
        ),
        Some(FontId::Face(8))
    );
    assert_eq!(
        preferred_font_for_cell(&families, CellAttrs::default(), false, true, None),
        Some(FontId::Face(1))
    );
    assert_eq!(
        preferred_font_for_cell(
            &families,
            CellAttrs::default(),
            true,
            true,
            Some(FontId::Face(8))
        ),
        None
    );
}

#[test]
fn aggregate_cell_metrics_keeps_largest_width_and_vertical_extents() {
    let metrics = aggregate_cell_metrics([
        ScaledCellMetrics {
            cell_width: 8,
            cell_height: 17,
            ascent: 12.0,
        },
        ScaledCellMetrics {
            cell_width: 11,
            cell_height: 16,
            ascent: 9.0,
        },
        ScaledCellMetrics {
            cell_width: 9,
            cell_height: 19,
            ascent: 14.0,
        },
    ]);

    assert_eq!(metrics.cell_width, 11);
    assert_eq!(metrics.cell_height, 21);
    assert_eq!(metrics.ascent, 14.0);
}

#[test]
fn cell_centering_y_offset_moves_high_symbol_down() {
    let offset = cell_centering_y_offset(20.0, 14.0, -3.0, 18.0);

    assert_eq!(offset, -4.0);
}

#[test]
fn nerd_symbol_family_priority_prefers_mono_symbol_face() {
    let plain = face_info(
        &[NERD_SYMBOL_FAMILY],
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
    );
    let mono = face_info(
        &[NERD_SYMBOL_FAMILY_MONO],
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
    );
    let patched = face_info(
        &["JetBrainsMono Nerd Font"],
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
    );

    assert_eq!(nerd_symbol_family_priority(&plain), Some(1));
    assert_eq!(nerd_symbol_family_priority(&mono), Some(2));
    assert_eq!(nerd_symbol_family_priority(&patched), Some(1));
}

fn remap_fixture(
    data: &mut [u8],
    start: u16,
    end: u16,
) {
    use read_fonts::TableProvider;
    use read_fonts::tables::cmap::CmapSubtable;

    let font = read_fonts::FontRef::from_index(data, 0).unwrap();
    let (_, _, CmapSubtable::Format4(cmap)) = font.cmap().unwrap().best_subtable().unwrap() else {
        panic!("expected format 4 fixture cmap");
    };
    let offset = cmap.offset_data().as_bytes().as_ptr() as usize - data.as_ptr() as usize;
    let fields = [
        (cmap.start_code_byte_range().start, start),
        (cmap.end_code_byte_range().start, end),
        (cmap.id_delta_byte_range().start, 1_u16.wrapping_sub(start)),
    ];
    for (pos, value) in fields {
        data[offset + pos..offset + pos + 2].copy_from_slice(&value.to_be_bytes());
    }
}

pub(crate) fn fixture_face(
    name: &str,
    cp: u16,
    wide: bool,
) -> fontdb::FaceInfo {
    use read_fonts::TableProvider;

    let mut data = include_bytes!("../resources/fonts/fallback-ligature-test.ttc").to_vec();
    remap_fixture(&mut data, cp, cp);
    if wide {
        let font = read_fonts::FontRef::from_index(&data, 0).unwrap();
        let glyph = font.glyf().unwrap().offset_data().as_bytes();
        let glyph_offset = glyph.as_ptr() as usize - data.as_ptr() as usize;
        let head = font.head().unwrap();
        let head_offset = head.offset_data().as_bytes().as_ptr() as usize - data.as_ptr() as usize;
        let units = head.units_per_em_byte_range();
        data[head_offset + units.start..head_offset + units.end]
            .copy_from_slice(&400_u16.to_be_bytes());
        data[glyph_offset + 6..glyph_offset + 8].copy_from_slice(&300_i16.to_be_bytes());
        data[glyph_offset + 19] = 250;
    }
    fontdb::FaceInfo {
        source: fontdb::Source::Binary(Arc::new(data)),
        ..face_info(&[name], fontdb::Weight::NORMAL, fontdb::Style::Normal)
    }
}

fn fixture_system(
    db: fontdb::Database,
    configured: Option<&str>,
) -> FontSystem {
    let mut fonts = FontSystem::new(None, 18.0, 1);
    let pending = Arc::new(loader::FontLoad::default());
    assert!(
        pending
            .fonts
            .set(Arc::new(loader::load_fonts_from_database(
                Arc::new(db),
                configured
            )))
            .is_ok()
    );
    fonts.discovery.pending_fonts = Some(pending);
    assert!(fonts.sync_loaded_fonts());
    fonts
}

impl FontSystem {
    pub(crate) fn shape_settled(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
    ) -> Vec<ShapedGlyph> {
        loop {
            let glyphs = self.shape_row(cells, attrs);
            self.snapshot.fonts.system.flush();
            if !self.sync_loaded_fonts() {
                return glyphs;
            }
        }
    }
}

#[test]
fn fallback_publication_waits_for_each_context_to_sync() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Installed", 0x0915, false));
    let mut fonts = fixture_system(db, None);
    let mut fork = fonts.fork();
    let shape = |fonts: &mut FontSystem| {
        fonts.shape_row(&[SmolStr::new("क")], &[CellAttrs::empty()])[0].font_id
    };
    let generation = fonts.font_generation();
    let before_text = fonts.fallback_misses();
    fonts.shape_row(&[SmolStr::new("A")], &[CellAttrs::empty()]);
    let settled = fonts.fallback_since(before_text);
    let before_scan = fonts.fallback_misses();
    assert_eq!(shape(&mut fonts), FontId::Missing);
    let scanning = fonts.fallback_since(before_scan);
    assert!(scanning.is_current(&fonts));
    fonts.snapshot.fonts.system.flush();
    assert!(!fonts.snapshot.fonts.system.faces[0].is_loaded());
    assert!(fonts.sync_loaded_fonts());
    assert!(!scanning.is_current(&fonts));
    assert!(settled.is_current(&fonts));
    assert_eq!(fonts.font_generation(), generation);
    let before_load = fonts.fallback_misses();
    assert_eq!(shape(&mut fonts), FontId::Missing);
    let loading = fonts.fallback_since(before_load);
    fonts.snapshot.fonts.system.flush();
    assert!(fonts.snapshot.fonts.system.faces[0].is_loaded());
    assert_eq!(shape(&mut fonts), FontId::Missing);
    assert!(loading.is_current(&fonts));
    let plans = fonts.shape_cache.plan_cache.len();
    assert!(plans > 0);
    assert!(fonts.sync_loaded_fonts());
    assert_eq!(fonts.shape_cache.plan_cache.len(), plans);
    assert_eq!(fonts.font_generation(), generation);
    assert!(settled.is_current(&fonts));
    assert!(!loading.is_current(&fonts));
    assert_eq!(shape(&mut fonts), FontId::System(0));
    assert_eq!(fork.font_generation(), generation);
    assert_eq!(shape(&mut fork), FontId::Missing);
    assert!(fork.sync_loaded_fonts());
    assert_eq!(shape(&mut fork), FontId::System(0));
    fonts.snapshot.fonts.system.flush();
    assert!(!fonts.sync_loaded_fonts());
    assert!(!fork.sync_loaded_fonts());
}

#[test]
fn renderer_wakes_for_fallback_work_requested_by_a_fork() {
    use std::time::Duration;
    use std::time::Instant;

    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Installed", 0x0915, false));
    let mut renderer = fixture_system(db, None);
    renderer.wake_when_fonts_ready(std::thread::current());
    let mut fork = renderer.fork();
    let cells = [SmolStr::new("क")];
    let attrs = [CellAttrs::empty()];
    let deadline = Instant::now() + Duration::from_secs(5);
    for _ in 0..2 {
        fork.shape_row(&cells, &attrs);
        while !renderer.sync_loaded_fonts() {
            std::thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            assert!(Instant::now() < deadline, "renderer did not wake");
        }
        assert!(fork.sync_loaded_fonts());
    }
    assert_eq!(
        renderer.shape_row(&cells, &attrs)[0].font_id,
        FontId::System(0)
    );
}

#[test]
fn settled_misses_and_hits_survive_unrelated_fallback_loads() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("First", 0x0915, false));
    db.push_face_info(fixture_face("Other", 0x0917, false));
    let mut fonts = fixture_system(db, None);
    let cells = ["\u{10fffd}", "\u{0915}", "\u{0378}"].map(SmolStr::new);
    let attrs = [CellAttrs::empty(); 3];
    let keys = |fonts: &mut FontSystem| {
        let mut glyphs = fonts.shape_settled(&cells, &attrs);
        glyphs.sort_by_key(|g| g.col);
        glyphs
            .into_iter()
            .map(|g| (g.font_id, g.glyph_id))
            .collect::<Vec<_>>()
    };
    let before = keys(&mut fonts);
    assert_eq!(before.len(), 3);
    assert_eq!(before[0], (FontId::Missing, 0));
    assert_eq!(before[1].0, FontId::System(0));
    assert_eq!(before[2], before[0]);
    let misses = fonts.fallback_misses();
    fonts.shape_row(&cells, &attrs);
    let dependency = fonts.fallback_since(misses);
    let other = fonts.shape_settled(&[SmolStr::new("\u{0917}")], &[CellAttrs::empty()]);
    assert_eq!(other[0].font_id, FontId::System(1));
    assert!(dependency.is_current(&fonts));
    assert_eq!(keys(&mut fonts), before);
}

#[test]
fn fallback_requests_distinct_faces_together_without_skipping_priority() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("First", 0x0915, false));
    db.push_face_info(fixture_face("Duplicate", 0x0915, false));
    db.push_face_info(fixture_face("Other", 0x0917, false));
    let mut fonts = fixture_system(db, None);
    let cells = ["क", "ग"].map(SmolStr::new);
    let attrs = [CellAttrs::empty(); 2];
    fonts.shape_row(&cells, &attrs);
    fonts.snapshot.fonts.system.flush();
    assert!(fonts.sync_loaded_fonts());
    fonts.shape_row(&cells, &attrs);
    fonts.snapshot.fonts.system.flush();
    assert!(fonts.sync_loaded_fonts());
    let glyphs = fonts.shape_row(&cells, &attrs);
    assert_eq!(
        glyphs.iter().map(|g| g.font_id).collect::<Vec<_>>(),
        [FontId::System(0), FontId::System(2)]
    );
    assert!(!fonts.snapshot.fonts.system.faces[1].is_loaded());
}

#[test]
fn disappeared_fallback_advances_to_the_next_covering_face() {
    let mut db = fontdb::Database::new();
    let mut first = fixture_face("Removed", 0x0915, false);
    let fontdb::Source::Binary(bytes) = first.source else {
        unreachable!();
    };
    let path = std::env::temp_dir().join(format!("term41-removed-{}.ttc", std::process::id()));
    std::fs::write(&path, bytes.as_ref().as_ref()).unwrap();
    first.source = fontdb::Source::File(path.clone());
    db.push_face_info(first);
    db.push_face_info(fixture_face("Available", 0x0915, false));
    let mut fonts = fixture_system(db, None);
    let cells = [SmolStr::new("क")];
    let attrs = [CellAttrs::empty()];
    fonts.shape_row(&cells, &attrs);
    fonts.snapshot.fonts.system.flush();
    std::fs::remove_file(path).unwrap();
    assert!(fonts.sync_loaded_fonts());
    assert_eq!(
        fonts.shape_settled(&cells, &attrs)[0].font_id,
        FontId::System(1)
    );
    assert!(!fonts.snapshot.fonts.system.faces[0].is_loaded());
}

#[test]
fn installed_unicode_fallback_loads_only_covering_faces_and_keeps_grid_metrics() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Irrelevant", 0x0917, false));
    db.push_face_info(fixture_face("Installed", 0x0915, false));
    db.push_face_info(fixture_face("Later", 0x0915, false));
    let mut fonts = fixture_system(db, None);
    let metrics = (
        fonts.display.cell_width,
        fonts.display.cell_height,
        fonts.baseline_offset(),
    );
    let generation = fonts.font_generation();
    let loaded = |fonts: &FontSystem| {
        fonts
            .snapshot
            .fonts
            .system
            .faces
            .iter()
            .map(|face| face.is_loaded())
            .collect::<Vec<_>>()
    };
    assert_eq!(loaded(&fonts), [false, false, false]);
    let cells = ["A", "█", "क", "\u{0378}"].map(SmolStr::new);
    let attrs = [CellAttrs::empty(); 4];
    let glyphs = fonts.shape_settled(&cells, &attrs);
    let at = |col| glyphs.iter().find(|glyph| glyph.col == col).unwrap();
    assert_eq!(at(0).font_id, FontId::EmbeddedFallback);
    assert_eq!(at(1).font_id, FontId::CellGraphic);
    assert_eq!(at(2).font_id, FontId::System(1));
    assert_eq!(at(3).font_id, FontId::Missing);
    assert_eq!(loaded(&fonts), [false, true, false]);
    let raster = GlyphRasterRequest::unscaled(at(2), [0; 3]).rasterize(&fonts);
    assert!(raster.bitmap.iter().any(|&channel| channel != 0));
    let mut fork = fonts.fork();
    let reshaped = fork.shape_row(&cells, &attrs);
    assert_eq!(
        reshaped
            .iter()
            .find(|glyph| glyph.col == 2)
            .unwrap()
            .font_id,
        at(2).font_id
    );
    assert_eq!(
        metrics,
        (
            fonts.display.cell_width,
            fonts.display.cell_height,
            fonts.baseline_offset()
        )
    );
    assert_eq!(generation, fonts.font_generation());
}

#[test]
fn private_use_skips_system_discovery_and_unrelated_installed_faces() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Symbols", 0xe03e, false));
    db.push_face_info(fixture_face("Text", 0x0915, false));
    let mut fonts = fixture_system(db.clone(), None);
    let cells = ["\u{e03e}", "\u{f0001}", "\u{10fffd}"].map(SmolStr::new);
    let mut glyphs = fonts.shape_settled(&cells, &[CellAttrs::empty(); 3]);
    glyphs.sort_by_key(|g| g.col);
    assert_eq!(glyphs.len(), cells.len());
    assert_eq!(glyphs[0].font_id, FontId::Missing);
    assert_eq!(glyphs[1].font_id, FontId::EmbeddedFallback);
    assert_eq!(glyphs[2].font_id, FontId::Missing);
    assert_eq!(fonts.fallback_misses(), 0);

    let mixed = [cells[0].clone(), SmolStr::new("\u{0915}")];
    let mut glyphs = fonts.shape_settled(&mixed, &[CellAttrs::empty(); 2]);
    glyphs.sort_by_key(|g| g.col);
    assert_eq!(glyphs[0].font_id, FontId::Missing);
    assert_eq!(glyphs[1].font_id, FontId::System(1));
    assert!(!fonts.snapshot.fonts.system.faces[0].is_loaded());

    let mut configured = fixture_system(db, Some("Symbols"));
    let glyphs = configured.shape_row(&cells[..1], &[CellAttrs::empty()]);
    assert_eq!(
        (glyphs[0].font_id, glyphs[0].glyph_id),
        (FontId::Face(0), 1)
    );
}

#[test]
fn undefined_downloaded_slot_does_not_claim_the_literal_nerd_font_symbol() {
    let mut fonts = fixture_system(fontdb::Database::new(), None);
    let cells = [encode_drcs_cell(1).unwrap(), SmolStr::new("\u{f0001}")];
    let glyphs = DrcsGlyphMap::default();
    let context = Some(DrcsContext {
        geometry: DrcsGeometryClass::Col80Line24,
        glyphs: &glyphs,
    });
    let shaped = fonts.shape_row_with_drcs(&cells, &[CellAttrs::empty(); 2], context);
    assert_eq!(shaped.len(), 1);
    let literal = &shaped[0];
    assert_eq!(literal.col, 1);
    assert_eq!(literal.font_id, FontId::EmbeddedFallback);
}

#[test]
fn configured_nerd_font_skips_automatic_symbol_fallback() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Text", 0x0915, false));
    db.push_face_info(fixture_face("Chosen Nerd Font", 0xe0b0, false));
    db.push_face_info(fixture_face("Other Nerd Font Mono", 0xe0a0, false));
    let mut fonts = fixture_system(db, Some("Text, Chosen Nerd Font"));
    assert_eq!(fonts.snapshot.fonts.faces.len(), 2);
    let glyphs = fonts.shape_row(&[SmolStr::new("\u{e0b0}")], &[CellAttrs::empty()]);
    assert_eq!(
        (glyphs[0].font_id, glyphs[0].glyph_id),
        (FontId::Face(1), 1)
    );
}

#[test]
fn nerd_font_discovery_uses_the_first_usable_regular_face_per_family() {
    let mut db = fontdb::Database::new();
    let mut bold = fixture_face("Test Nerd Font", 0xe0a0, false);
    bold.weight = fontdb::Weight::BOLD;
    db.push_face_info(bold);
    db.push_face_info(fixture_face("Test Nerd Font", 0x0915, false));
    db.push_face_info(fixture_face("Test Nerd Font", 0xe0b0, false));
    db.push_face_info(fixture_face("TEST NERD FONT", 0xe0a0, false));
    let mut fonts = fixture_system(db, None);
    let glyphs = fonts.shape_row(&[SmolStr::new("\u{e0b0}")], &[CellAttrs::empty()]);
    assert_eq!(
        (glyphs[0].font_id, glyphs[0].glyph_id),
        (FontId::Face(0), 1)
    );
}

#[test]
fn installed_fallback_respects_configured_and_nerd_symbol_priority() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Installed", 0x0915, false));
    db.push_face_info(fixture_face("Configured", 0x0915, false));
    db.push_face_info(fixture_face("Symbols Nerd Font Mono", 0xe0b0, false));
    let mut fonts = fixture_system(db, Some("Configured"));
    let cells = ["क", "\u{e0b0}", "A"].map(SmolStr::new);
    let mut glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
    glyphs.sort_by_key(|glyph| glyph.col);
    assert_eq!(
        glyphs.iter().map(|glyph| glyph.font_id).collect::<Vec<_>>(),
        [FontId::Face(0), FontId::Face(1), FontId::EmbeddedFallback]
    );
    assert!(!fonts.snapshot.fonts.system.faces[0].is_loaded());
}

#[test]
fn installed_fallback_uses_the_available_cell_span() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Wide", 0x4e01, true));
    db.push_face_info(fixture_face("Narrow", 0x4e01, false));
    let mut fonts = fixture_system(db, None);
    let cells = [SmolStr::new("丁"), SmolStr::default()];
    let narrow = fonts.shape_settled(&cells[..1], &[CellAttrs::empty()]);
    assert_eq!(
        (narrow[0].font_id, narrow[0].cells_wide),
        (FontId::System(1), 1)
    );
    assert_eq!(narrow[0].x_scale, 1.0);
    let wide = fonts.shape_row(&cells, &[CellAttrs::empty(); 2]);
    assert_eq!(
        (wide[0].font_id, wide[0].cells_wide),
        (FontId::System(0), 2)
    );
}

#[test]
fn oversized_system_outline_rasterizes_within_allocated_cell() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Wide", 0x2b56, true));
    let mut fonts = fixture_system(db, None);
    let cells = [
        SmolStr::new("\u{2b56}"),
        SmolStr::new("A"),
        SmolStr::new("\u{0378}"),
    ];
    let attrs = [CellAttrs::empty(); 3];
    let glyphs = fonts.shape_settled(&cells, &attrs);
    let at = |col| glyphs.iter().find(|glyph| glyph.col == col).unwrap();
    let fitted = at(0);
    assert_eq!(
        (fitted.font_id, fitted.glyph_id, fitted.cells_wide),
        (FontId::System(0), 1, 1)
    );
    assert!(fitted.x_scale > 0.0 && fitted.x_scale < 1.0);
    assert_eq!(at(1).x_scale, 1.0);
    assert_eq!(at(2).font_id, FontId::Missing);

    let natural = fonts.shape_row(&[cells[0].clone(), SmolStr::default()], &attrs[..2]);
    let natural = &natural[0];
    assert_eq!(
        (natural.font_id, natural.glyph_id, natural.cells_wide),
        (FontId::System(0), 1, 2)
    );
    assert_eq!(natural.x_scale, 1.0);
    assert_eq!(natural.x_advance, fitted.x_advance);
    assert_eq!(natural.y_offset, fitted.y_offset);
    assert_eq!(fonts.grapheme_widths().columns(&cells[0], attrs[0]), 2);
    let mut narrow_grid = fonts.fork();
    narrow_grid
        .set_cell_dimensions(4, narrow_grid.cell_height())
        .unwrap();
    let narrow = narrow_grid.shape_row(&[cells[0].clone(), SmolStr::default()], &attrs[..2]);
    assert!(narrow[0].x_scale < 1.0);
    assert_eq!(
        narrow_grid.grapheme_widths().columns(&cells[0], attrs[0]),
        1
    );

    for bold in [false, true] {
        let rasterize = |glyph: &ShapedGlyph| {
            GlyphRasterRequest {
                synthetic_bold: bold,
                ..GlyphRasterRequest::unscaled(glyph, [0; 3])
            }
            .rasterize(&fonts)
        };
        let raster = rasterize(fitted);
        let original = rasterize(natural);
        assert!(raster.width < original.width);
        assert_eq!(raster.height, original.height);
        assert_eq!(raster.bearing_y, original.bearing_y);
        assert_eq!(raster.ink_rows(), original.ink_rows());
        assert!(raster.ink_rows().is_some());
        let origin = (fitted.x_offset + raster.bearing_x as f32).floor() as i32;
        for (i, pixel) in raster.bitmap.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] != 0 {
                let x = origin + (i % raster.width as usize) as i32;
                assert!(
                    (0..fonts.display.cell_width as i32).contains(&x),
                    "ink at {x}"
                );
            }
        }
    }
}

#[test]
fn fitted_system_cluster_keeps_script_glyph_order_and_relative_positions() {
    use read_fonts::TableProvider;
    use read_fonts::tables::cmap::CmapSubtable;

    let mut data = include_bytes!("../resources/fonts/fallback-ligature-test.ttc").to_vec();
    let font = read_fonts::FontRef::from_index(&data, 1).unwrap();
    let (_, _, CmapSubtable::Format4(cmap)) = font.cmap().unwrap().best_subtable().unwrap() else {
        panic!("expected format 4 fixture cmap");
    };
    let offset = cmap.offset_data().as_bytes().as_ptr() as usize - data.as_ptr() as usize;
    let fields = [
        cmap.start_code_byte_range(),
        cmap.end_code_byte_range(),
        cmap.id_delta_byte_range(),
    ];
    for (index, cp) in [0x0915_u16, 0x093f].into_iter().enumerate() {
        let values = [cp, cp, (index as u16 + 1).wrapping_sub(cp)];
        for (field, value) in fields.iter().zip(values) {
            let pos = offset + field.start + 2 * index;
            data[pos..pos + 2].copy_from_slice(&value.to_be_bytes());
        }
    }
    let mut db = fontdb::Database::new();
    db.push_face_info(fontdb::FaceInfo {
        index: 1,
        source: fontdb::Source::Binary(Arc::new(data)),
        ..face_info(
            &["Installed"],
            fontdb::Weight::NORMAL,
            fontdb::Style::Normal,
        )
    });
    let mut fonts = fixture_system(db, None);
    let text = SmolStr::new("कि");
    let attrs = [CellAttrs::empty(); 2];
    let fitted = fonts.shape_settled(std::slice::from_ref(&text), &attrs[..1]);
    let natural = fonts.shape_row(&[text, SmolStr::default()], &attrs);
    let ids = |glyphs: &[ShapedGlyph]| glyphs.iter().map(|g| g.glyph_id).collect::<Vec<_>>();
    assert_eq!(ids(&natural), [1, 2]);
    assert_eq!(ids(&fitted), ids(&natural));
    let scale = fitted[0].x_scale;
    assert!(scale > 0.0 && scale < 1.0);
    for (fitted, natural) in fitted.iter().zip(&natural) {
        assert_eq!(
            (fitted.col, fitted.cells_wide, fitted.font_id),
            (0, 1, FontId::System(0))
        );
        assert_eq!(
            (natural.col, natural.cells_wide, natural.font_id),
            (0, 2, FontId::System(0))
        );
        assert_eq!(fitted.x_scale, scale);
        assert_eq!(natural.x_scale, 1.0);
        assert_eq!(fitted.x_advance, natural.x_advance);
        assert_eq!(fitted.y_offset, natural.y_offset);
    }
    let step = |glyphs: &[ShapedGlyph]| glyphs[1].x_offset - glyphs[0].x_offset;
    assert!(step(&natural) > 0.0);
    assert!((step(&fitted) - step(&natural) * scale).abs() < 0.0001);
}

#[test]
fn ambiguous_width_cache_tracks_style_metrics_and_context() {
    let mut fonts = FontSystem::new(None, 18.0, 1);
    let regular = CellAttrs::empty();
    let dot = "\u{2026}";
    fonts.set_cell_dimensions(10, fonts.cell_height()).unwrap();
    for _ in 0..10 {
        assert_eq!(fonts.ambiguous_columns(dot, regular), 1);
    }
    assert_eq!(fonts.shape_cache.width_cache.len(), 1);
    fonts.ambiguous_columns(dot, CellAttrs::BOLD);
    assert_eq!(fonts.shape_cache.width_cache.len(), 2);
    assert!(fonts.fork().shape_cache.width_cache.is_empty());
    let mut widths = fonts.grapheme_widths();
    assert_eq!(widths.columns(dot, regular), 1);
    let generation = fonts.font_generation();
    let height = fonts.cell_height();
    assert!(fonts.set_cell_dimensions(0, height).is_err());
    assert!(fonts.set_cell_dimensions(5, 0).is_err());
    assert_eq!(fonts.grid_dimensions(50, height), (5, 1));
    assert_eq!(fonts.font_generation(), generation);
    assert!(widths.matches(&fonts));

    fonts.set_cell_dimensions(5, fonts.cell_height()).unwrap();
    assert!(fonts.shape_cache.width_cache.is_empty());
    assert!(!widths.matches(&fonts));
    widths.refresh(&fonts);
    assert!(widths.matches(&fonts));
    assert_eq!(widths.columns(dot, regular), 2);
    assert_eq!(fonts.ambiguous_columns(dot, regular), 2);
    fonts.set_scale_factor(2.0);
    assert!(fonts.shape_cache.width_cache.is_empty());
    assert_eq!(fonts.ambiguous_columns(dot, regular), 1);
    fonts.reload(None, 16.0, 1);
    assert!(fonts.shape_cache.width_cache.is_empty());
}

#[test]
fn width_resolver_expires_when_fallback_changes_without_new_metrics() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Wide", 0x2b56, true));
    let mut fonts = fixture_system(db, None);
    let mut widths = fonts.grapheme_widths();
    let text = "\u{2b56}";
    let style = CellAttrs::empty();
    let earlier = fonts.fork();
    assert_eq!(widths.columns(text, style), 1);
    assert!(widths.matches(&fonts));

    fonts.shape_settled(&[SmolStr::new(text), SmolStr::default()], &[style; 2]);
    assert!(!widths.matches(&fonts));
    widths.refresh(&fonts);
    assert!(widths.matches(&fonts));
    assert_eq!(widths.columns(text, style), 2);
    widths.refresh(&earlier);
    assert_eq!(widths.columns(text, style), 1);
}

#[test]
fn ambiguous_grapheme_width_measures_the_two_cell_fallback() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Wide", 0x2b56, true));
    db.push_face_info(fixture_face("Narrow", 0x2b56, false));
    let mut fonts = fixture_system(db, None);
    let cells = [SmolStr::new("\u{2b56}"), SmolStr::default()];
    let attrs = [CellAttrs::empty(); 2];

    let narrow = fonts.shape_settled(&cells[..1], &attrs[..1]);
    assert_eq!(
        (narrow[0].font_id, narrow[0].cells_wide),
        (FontId::System(1), 1)
    );
    let wide = fonts.shape_row(&cells, &attrs);
    assert_eq!(
        (wide[0].font_id, wide[0].cells_wide),
        (FontId::System(0), 2)
    );

    let mut widths = fonts.grapheme_widths();
    assert_eq!(widths.columns(&cells[0], attrs[0]), 2);
}

pub(super) fn color_fixture_face(
    name: &str,
    cp: u16,
) -> fontdb::FaceInfo {
    let mut data = include_bytes!("../resources/fonts/colr-clip-test.ttf").to_vec();
    remap_fixture(&mut data, cp, cp + 1);
    fontdb::FaceInfo {
        source: fontdb::Source::Binary(Arc::new(data)),
        ..face_info(&[name], fontdb::Weight::NORMAL, fontdb::Style::Normal)
    }
}

#[test]
fn installed_color_emoji_takes_precedence_only_for_emoji_presentation() {
    let mut db = fontdb::Database::new();
    db.push_face_info(color_fixture_face("Installed Color", 0x2600));
    let mut fonts = fixture_system(db, None);
    for (text, expected) in [
        ("☀\u{fe0e}", FontId::EmbeddedFallback),
        ("☀\u{fe0f}", FontId::System(0)),
    ] {
        let glyphs = fonts.shape_settled(&[SmolStr::new(text)], &[CellAttrs::empty()]);
        assert_eq!(glyphs[0].font_id, expected);
        let glyph = &glyphs[0];
        let raster = GlyphRasterRequest::unscaled(glyph, [0; 3]).rasterize(&fonts);
        assert_eq!(raster.is_color, expected == FontId::System(0));
    }
}

#[test]
fn configured_monochrome_defers_to_installed_color_for_emoji_presentation() {
    for (cp, emoji, text) in [
        (0x2600, "☀\u{fe0f}", "☀\u{fe0e}"),
        (0x231a, "⌚", "⌚\u{fe0e}"),
    ] {
        let mut db = fontdb::Database::new();
        db.push_face_info(fixture_face("Configured Mono", cp, false));
        db.push_face_info(fixture_face("Installed Mono", cp, false));
        db.push_face_info(color_fixture_face("Unrelated Color", 0x2615));
        let shape = |fonts: &mut FontSystem, cluster| {
            let cells = [SmolStr::new(cluster), SmolStr::default()];
            let glyphs = fonts.shape_settled(&cells, &[CellAttrs::empty(); 2]);
            let glyph = &glyphs[0];
            assert_eq!((glyph.col, glyph.cells_wide), (0, 2));
            let raster = GlyphRasterRequest::unscaled(glyph, [0; 3]).rasterize(fonts);
            assert!(raster.bitmap.iter().any(|&channel| channel != 0));
            (glyph.font_id, raster.is_color)
        };
        let loaded_faces = |fonts: &FontSystem| {
            fonts
                .snapshot
                .fonts
                .system
                .faces
                .iter()
                .map(|face| face.is_loaded())
                .collect::<Vec<_>>()
        };
        let mut fonts = fixture_system(db.clone(), Some("Configured Mono"));
        assert_eq!(shape(&mut fonts, emoji), (FontId::Face(0), false));
        assert_eq!(loaded_faces(&fonts), [false, false]);

        db.push_face_info(color_fixture_face("Installed Color", cp));
        db.push_face_info(color_fixture_face("Other Color", cp));
        let mut fonts = fixture_system(db.clone(), Some("Configured Mono"));
        let metrics = (
            fonts.display.cell_width,
            fonts.display.cell_height,
            fonts.baseline_offset(),
        );
        let generation = fonts.font_generation();
        assert_eq!(shape(&mut fonts, text), (FontId::Face(0), false));
        assert_eq!(loaded_faces(&fonts), [false, false, false, false]);
        assert_eq!(shape(&mut fonts, emoji), (FontId::System(2), true));
        assert_eq!(loaded_faces(&fonts), [false, false, true, false]);
        assert_eq!(
            metrics,
            (
                fonts.display.cell_width,
                fonts.display.cell_height,
                fonts.baseline_offset()
            )
        );
        assert_eq!(generation, fonts.font_generation());

        let mut fonts = fixture_system(db, Some("Configured Mono, Other Color"));
        assert_eq!(shape(&mut fonts, emoji), (FontId::Face(1), true));
        assert_eq!(shape(&mut fonts, text), (FontId::Face(0), false));
        assert_eq!(loaded_faces(&fonts), [false, false, false]);
    }
}

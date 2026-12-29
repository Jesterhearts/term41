use super::*;
use crate::families::FamilyVariants;
use crate::families::cluster_has_private_use;
use crate::families::cluster_prefers_color;
use crate::families::preferred_font_for_cell;
use crate::loader::NERD_SYMBOL_FAMILY;
use crate::loader::NERD_SYMBOL_FAMILY_MONO;
use crate::loader::nerd_symbol_family_priority;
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
    let mut first = FontSystem::embedded(18.0, 1);
    let mut second = FontSystem::embedded(18.0, 1);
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
    let mut first = FontSystem::embedded(18.0, 1);
    let mut second = FontSystem::embedded(18.0, 1);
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
    let mut first = FontSystem::embedded(18.0, 1);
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

pub(crate) fn remap_fixture(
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
    let mut fonts = FontSystem::embedded(18.0, 1);
    let pending = Arc::new(loader::FontLoad::default());
    assert!(
        pending
            .fonts
            .set(Arc::new(loader::load_fonts_from_database(&db, configured)))
            .is_ok()
    );
    fonts.discovery.pending_fonts = Some(pending);
    assert!(fonts.sync_loaded_fonts());
    fonts
}

#[test]
fn unconfigured_installed_non_monospace_faces_are_not_loaded() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("UnconfiguredScript", 0x0915, false));
    let mut fonts = fixture_system(db.clone(), None);
    assert!(fonts.snapshot.fonts.faces.is_empty());

    let cells = ["A", "█", "क", "\u{0378}"].map(SmolStr::new);
    let attrs = [CellAttrs::empty(); 4];
    let glyphs = fonts.shape_row(&cells, &attrs);
    let at = |col| glyphs.iter().find(|glyph| glyph.col == col).unwrap();
    assert_eq!(at(0).font_id, FontId::EmbeddedFallback);
    assert_eq!(at(1).font_id, FontId::CellGraphic);
    assert_eq!(at(2).font_id, FontId::Missing);
    assert_eq!(at(3).font_id, FontId::Missing);

    // Explicitly configuring the script font enables it in user order.
    let mut configured = fixture_system(db, Some("UnconfiguredScript"));
    let glyphs = configured.shape_row(&cells, &attrs);
    let at = |col| glyphs.iter().find(|glyph| glyph.col == col).unwrap();
    assert_eq!(at(2).font_id, FontId::Face(0));
    let raster = GlyphRasterRequest::unscaled(at(2), [0; 3]).rasterize(&configured);
    assert!(raster.bitmap.iter().any(|&channel| channel != 0));
}

#[test]
fn default_system_monospace_is_used_before_embedded_fallback() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Configured", u16::from(b'A'), false));
    let mut sys_mono = fixture_face("SystemMono", u16::from(b'0'), false);
    sys_mono.monospaced = true;
    let fontdb::Source::Binary(bytes) = sys_mono.source else {
        unreachable!();
    };
    let mut data = bytes.as_ref().as_ref().to_vec();
    remap_fixture(&mut data, u16::from(b'0'), u16::from(b'B'));
    sys_mono.source = fontdb::Source::Binary(Arc::new(data));
    db.push_face_info(sys_mono);
    db.set_monospace_family("SystemMono");

    let mut fonts = fixture_system(db.clone(), Some("Configured"));
    let cells = ["A", "B", "z"].map(SmolStr::new);
    let mut glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
    glyphs.sort_by_key(|glyph| glyph.col);
    assert_eq!(
        glyphs.iter().map(|glyph| glyph.font_id).collect::<Vec<_>>(),
        [
            FontId::Face(0),          // Configured primary
            FontId::Face(1),          // Default system monospace
            FontId::EmbeddedFallback, // Fairfax HD as last resort
        ]
    );

    // Without a user config, default system monospace is primary and Fairfax
    // HD remains last resort.
    let mut default_fonts = fixture_system(db, None);
    let mut glyphs = default_fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
    glyphs.sort_by_key(|glyph| glyph.col);
    assert_eq!(
        glyphs.iter().map(|glyph| glyph.font_id).collect::<Vec<_>>(),
        [FontId::Face(0), FontId::Face(0), FontId::EmbeddedFallback,]
    );
}

#[test]
fn private_use_skips_unrelated_installed_faces() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Symbols", 0xe03e, false));
    let mut fonts = fixture_system(db.clone(), None);
    let cells = ["\u{e03e}", "\u{f0001}", "\u{10fffd}"].map(SmolStr::new);
    let mut glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 3]);
    glyphs.sort_by_key(|g| g.col);
    assert_eq!(glyphs.len(), cells.len());
    assert_eq!(glyphs[0].font_id, FontId::Missing);
    assert_eq!(glyphs[1].font_id, FontId::EmbeddedFallback);
    assert_eq!(glyphs[2].font_id, FontId::Missing);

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
fn configured_and_nerd_symbol_priority_precedes_embedded_fallback() {
    let mut db = fontdb::Database::new();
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
fn ambiguous_grapheme_width_measures_the_two_cell_configured_fallback() {
    let mut db = fontdb::Database::new();
    db.push_face_info(fixture_face("Wide", 0x2b56, true));
    let mut fonts = fixture_system(db, Some("Wide"));
    // Match the 1-cell grid width of a regular 18px monospace font so the
    // wide glyph's advance spans two cells.
    fonts.set_cell_dimensions(9, fonts.cell_height()).unwrap();
    let cells = [SmolStr::new("\u{2b56}"), SmolStr::default()];
    let attrs = [CellAttrs::empty(); 2];

    let wide = fonts.shape_row(&cells, &attrs);
    assert_eq!((wide[0].font_id, wide[0].cells_wide), (FontId::Face(0), 2));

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
fn auto_color_emoji_takes_precedence_only_for_emoji_presentation() {
    let mut db = fontdb::Database::new();
    db.push_face_info(color_fixture_face("Installed Emoji", 0x2600));
    let mut fonts = fixture_system(db, None);
    assert_eq!(fonts.snapshot.fonts.auto_color_emoji, Some(FontId::Face(0)));
    assert!(fonts.snapshot.fonts.faces[0].load_attempted());

    // Non-emoji coverage queries stay definite (`Some(false)`) when the
    // auto-detected color emoji face is present.
    assert_eq!(fonts.glyph_coverage().covers('\u{0378}'), Some(false));

    // Text presentation (VS15) uses Fairfax HD instead of the color emoji font.
    let text_glyphs = fonts.shape_row(&[SmolStr::new("☀\u{fe0e}")], &[CellAttrs::empty()]);
    assert_eq!(text_glyphs[0].font_id, FontId::EmbeddedFallback);
    let text_raster = GlyphRasterRequest::unscaled(&text_glyphs[0], [0; 3]).rasterize(&fonts);
    assert!(!text_raster.is_color);

    // Emoji presentation (VS16) renders the auto color emoji face.
    let emoji_glyphs = fonts.shape_row(&[SmolStr::new("☀\u{fe0f}")], &[CellAttrs::empty()]);
    assert_eq!(emoji_glyphs[0].font_id, FontId::Face(0));
    let emoji_raster = GlyphRasterRequest::unscaled(&emoji_glyphs[0], [0; 3]).rasterize(&fonts);
    assert!(emoji_raster.is_color);
}

#[test]
fn configured_monochrome_defers_to_auto_color_emoji_for_emoji_presentation() {
    for (cp, emoji, text) in [
        (0x2600, "☀\u{fe0f}", "☀\u{fe0e}"),
        (0x231a, "⌚", "⌚\u{fe0e}"),
    ] {
        let mut db = fontdb::Database::new();
        db.push_face_info(fixture_face("Configured Mono", cp, false));
        db.push_face_info(color_fixture_face("Unrelated Color", 0x2615));
        let shape = |fonts: &mut FontSystem, cluster| {
            let cells = [SmolStr::new(cluster), SmolStr::default()];
            let glyphs = fonts.shape_row(&cells, &[CellAttrs::empty(); 2]);
            let glyph = &glyphs[0];
            assert_eq!((glyph.col, glyph.cells_wide), (0, 2));
            let raster = GlyphRasterRequest::unscaled(glyph, [0; 3]).rasterize(fonts);
            assert!(raster.bitmap.iter().any(|&channel| channel != 0));
            (glyph.font_id, raster.is_color)
        };
        let mut fonts = fixture_system(db.clone(), Some("Configured Mono"));
        assert_eq!(fonts.snapshot.fonts.faces.len(), 1);
        assert_eq!(shape(&mut fonts, emoji), (FontId::Face(0), false));

        db.push_face_info(color_fixture_face("Installed Emoji", cp));
        let mut fonts = fixture_system(db.clone(), Some("Configured Mono"));
        assert_eq!(fonts.snapshot.fonts.faces.len(), 2);
        let metrics = (
            fonts.display.cell_width,
            fonts.display.cell_height,
            fonts.baseline_offset(),
        );
        let generation = fonts.font_generation();
        assert_eq!(shape(&mut fonts, text), (FontId::Face(0), false));
        assert_eq!(shape(&mut fonts, emoji), (FontId::Face(1), true));
        assert_eq!(
            metrics,
            (
                fonts.display.cell_width,
                fonts.display.cell_height,
                fonts.baseline_offset()
            )
        );
        assert_eq!(generation, fonts.font_generation());

        // An explicitly configured color font takes precedence for emoji it
        // covers ahead of the auto-detected emoji fallback.
        db.push_face_info(color_fixture_face("Other Color", cp));
        let mut fonts = fixture_system(db.clone(), Some("Configured Mono, Other Color"));
        assert_eq!(fonts.snapshot.fonts.faces.len(), 3);
        assert_eq!(shape(&mut fonts, emoji), (FontId::Face(1), true));
        assert_eq!(shape(&mut fonts, text), (FontId::Face(0), false));
    }

    // When a configured color font has partial emoji coverage, missing emoji
    // still fall back to the auto-detected system color emoji font.
    let mut db = fontdb::Database::new();
    db.push_face_info(color_fixture_face("Partial Color", 0x2600));
    db.push_face_info(color_fixture_face("Full Emoji", 0x231a));
    let mut fonts = fixture_system(db, Some("Partial Color"));
    assert_eq!(fonts.snapshot.fonts.faces.len(), 2);
    let sun = fonts.shape_row(&[SmolStr::new("☀\u{fe0f}")], &[CellAttrs::empty()]);
    assert_eq!(sun[0].font_id, FontId::Face(0));
    let watch = fonts.shape_row(&[SmolStr::new("⌚")], &[CellAttrs::empty()]);
    assert_eq!(watch[0].font_id, FontId::Face(1));
}

#[test]
fn styled_auto_color_emoji_participates_in_emoji_coverage_checks() {
    // Find a BMP Emoji_Presentation=Yes codepoint absent from Fairfax HD.
    let embedded = FontSystem::embedded(18.0, 1).glyph_coverage();
    let cp = ('\u{2000}'..='\u{ffff}')
        .find(|&ch| {
            let mut buf = [0; 4];
            families::cluster_prefers_color(ch.encode_utf8(&mut buf))
                && embedded.covers(ch) == Some(false)
        })
        .expect("expected a BMP emoji-presentation codepoint absent from Fairfax HD");
    let mut db = fontdb::Database::new();
    let mut bold_emoji = color_fixture_face("Noto Color Emoji", cp as u16);
    bold_emoji.families.extend([
        (
            "Apple Color Emoji".into(),
            fontdb::Language::English_UnitedStates,
        ),
        (
            "Segoe UI Emoji".into(),
            fontdb::Language::English_UnitedStates,
        ),
    ]);
    bold_emoji.weight = fontdb::Weight::BOLD;
    db.push_face_info(bold_emoji);

    let mut fonts = fixture_system(db, None);
    assert_eq!(fonts.snapshot.fonts.auto_color_emoji, Some(FontId::Face(0)));
    assert!(fonts.snapshot.fonts.faces[0].is_bold);

    // The preloaded styled auto color emoji face reports definite coverage for
    // its emoji codepoint while keeping non-emoji missing coverage
    // `Some(false)`.
    assert_eq!(fonts.glyph_coverage().covers(cp), Some(true));
    assert_eq!(fonts.glyph_coverage().covers('\u{0378}'), Some(false));

    let glyphs = fonts.shape_row(&[SmolStr::new(cp.to_string())], &[CellAttrs::empty()]);
    assert_eq!(glyphs[0].font_id, FontId::Face(0));
}

#[test]
fn styled_fallback_face_participates_in_glyph_coverage_checks() {
    let mut db = fontdb::Database::new();
    let mut regular = fixture_face("SystemMono", u16::from(b'0'), false);
    let fontdb::Source::Binary(bytes) = regular.source else {
        unreachable!();
    };
    let mut data = bytes.as_ref().as_ref().to_vec();
    remap_fixture(&mut data, u16::from(b'0'), u16::from(b'A'));
    regular.source = fontdb::Source::Binary(Arc::new(data));
    db.push_face_info(regular);

    let mut bold = fixture_face("SystemMono", 0x0915, false);
    bold.weight = fontdb::Weight::BOLD;
    db.push_face_info(bold);
    db.set_monospace_family("SystemMono");

    let mut fonts = fixture_system(db, None);
    for face in &fonts.snapshot.fonts.faces {
        face.load();
    }
    let glyphs = fonts.shape_row(&[SmolStr::new("क")], &[CellAttrs::empty()]);
    assert_eq!(glyphs[0].font_id, FontId::Face(1));
    assert_eq!(fonts.glyph_coverage().covers('क'), Some(true));

    // A non-TrueType mixed CFF/SVG face must not report coverage for a
    // monochrome CFF glyph that shaping rejects, while still reporting its
    // standalone SVG color glyph.
    let mut mixed_data = include_bytes!("../resources/fonts/mixed-cff-svg-test.otf").to_vec();
    {
        use read_fonts::TableProvider;
        use read_fonts::tables::cmap::CmapSubtable;

        let font = read_fonts::FontRef::from_index(&mixed_data, 0).unwrap();
        let (_, _, CmapSubtable::Format4(cmap)) = font.cmap().unwrap().best_subtable().unwrap()
        else {
            panic!("expected format 4 cmap");
        };
        let offset = cmap.offset_data().as_bytes().as_ptr() as usize - mixed_data.as_ptr() as usize;
        // Entry 0 maps 'A' -> gid 2 (monochrome CFF); remap to U+0378 (absent
        // from Fairfax HD) so coverage depends solely on the mixed face.
        let start = cmap.start_code_byte_range().start;
        let end = cmap.end_code_byte_range().start;
        let delta = cmap.id_delta_byte_range().start;
        let cp = 0x0378_u16;
        mixed_data[offset + start..offset + start + 2].copy_from_slice(&cp.to_be_bytes());
        mixed_data[offset + end..offset + end + 2].copy_from_slice(&cp.to_be_bytes());
        mixed_data[offset + delta..offset + delta + 2]
            .copy_from_slice(&2_u16.wrapping_sub(cp).to_be_bytes());
    }
    let mut mixed_db = fontdb::Database::new();
    let mut mixed_bold = fixture_face("MixedBold", 0x0378, false);
    mixed_bold.weight = fontdb::Weight::BOLD;
    mixed_bold.source = fontdb::Source::Binary(Arc::new(mixed_data));
    mixed_db.push_face_info(fixture_face("MixedBold", u16::from(b'A'), false));
    mixed_db.push_face_info(mixed_bold);

    let mut mixed_fonts = fixture_system(mixed_db, Some("MixedBold"));
    for face in &mixed_fonts.snapshot.fonts.faces {
        face.load();
    }
    let missing = mixed_fonts.shape_row(&[SmolStr::new("\u{0378}")], &[CellAttrs::empty()]);
    assert_eq!(missing[0].font_id, FontId::Missing);
    assert_eq!(mixed_fonts.glyph_coverage().covers('\u{0378}'), Some(false));
}

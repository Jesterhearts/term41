use read_fonts::TableProvider;
use read_fonts::tables::head::Head;
use read_fonts::types::GlyphId;

use crate::charmap::charmap_lookup;
use crate::families::FamilyVariants;
use crate::loader::FontSet;
use crate::loader::LoadedFont;
use crate::loader::loaded_font_ref;

#[derive(Debug, Clone, Copy)]
pub(crate) struct FontEmMetrics {
    pub(crate) ascender: f32,
    pub(crate) descender: f32,
    pub(crate) line_gap: f32,
    pub(crate) cell_width: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScaledCellMetrics {
    pub(crate) cell_width: u32,
    pub(crate) cell_height: u32,
    pub(crate) ascent: f32,
}

pub(crate) fn font_em_metrics(
    rf: &read_fonts::FontRef<'_>,
    head: Head,
) -> FontEmMetrics {
    let Ok(hhea) = rf.hhea() else {
        return FontEmMetrics {
            ascender: head.y_max() as f32,
            descender: head.y_min() as f32,
            line_gap: 0.0,
            cell_width: head.units_per_em() as f32,
        };
    };

    let em_glyph = charmap_lookup(rf, 'M');
    let em_advance = if em_glyph == 0 {
        None
    } else {
        rf.hmtx()
            .ok()
            .and_then(|hmtx| hmtx.advance(GlyphId::new(em_glyph)))
    };
    let cell_width = em_advance
        .filter(|advance| *advance > 0)
        .unwrap_or_else(|| hhea.advance_width_max().to_u16()) as f32;

    FontEmMetrics {
        ascender: hhea.ascender().to_i16() as f32,
        descender: hhea.descender().to_i16() as f32,
        line_gap: hhea.line_gap().to_i16() as f32,
        cell_width,
    }
}

#[test]
fn missing_em_glyph_uses_the_maximum_advance() {
    let mut data = include_bytes!("../resources/fonts/colr-clip-test.ttf").to_vec();
    let font = read_fonts::FontRef::new(&data).unwrap();
    let hhea = font.hhea().unwrap();
    let offset = hhea.offset_data().as_bytes().as_ptr() as usize - data.as_ptr() as usize;
    let max_advance = hhea.advance_width_max_byte_range();
    data[offset + max_advance.start..offset + max_advance.end]
        .copy_from_slice(&1200_u16.to_be_bytes());

    let font = read_fonts::FontRef::new(&data).unwrap();
    assert_eq!(charmap_lookup(&font, 'M'), 0);
    assert_eq!(font.hmtx().unwrap().advance(GlyphId::new(0)), Some(1000));
    assert_eq!(
        font_em_metrics(&font, font.head().unwrap()).cell_width,
        1200.0
    );
}

pub(crate) fn scaled_font_metrics(
    font: &LoadedFont,
    font_size: f32,
) -> ScaledCellMetrics {
    let scale = font_size / font.units_per_em;
    let ascent = (font.metrics.ascender * scale).max(0.0);
    let descent = (-font.metrics.descender * scale).max(0.0);
    let line_gap = (font.metrics.line_gap * scale).max(0.0);
    let cell_width = (font.metrics.cell_width * scale).ceil().max(1.0) as u32;
    let cell_height = (ascent + descent + line_gap).ceil().max(1.0) as u32;

    ScaledCellMetrics {
        cell_width,
        cell_height,
        // Split external leading evenly above ascent and below descent so
        // fonts with non-zero line_gap stay vertically centered in the cell.
        ascent: ascent + line_gap * 0.5,
    }
}

pub(crate) fn aggregate_cell_metrics(
    metrics: impl IntoIterator<Item = ScaledCellMetrics>
) -> ScaledCellMetrics {
    let mut cell_width = 1;
    let mut ascent = 1.0_f32;
    let mut descent_and_gap = 0.0_f32;

    for metric in metrics {
        cell_width = cell_width.max(metric.cell_width);
        ascent = ascent.max(metric.ascent);
        descent_and_gap = descent_and_gap.max(metric.cell_height as f32 - metric.ascent);
    }

    ScaledCellMetrics {
        cell_width,
        cell_height: (ascent + descent_and_gap).ceil().max(1.0) as u32,
        ascent,
    }
}

fn covers_basic_ascii(loaded: &LoadedFont) -> bool {
    loaded_font_ref(loaded)
        .is_ok_and(|rf| charmap_lookup(&rf, 'A') != 0 && charmap_lookup(&rf, '0') != 0)
}

/// Find the primary non-color text family whose loaded style variants define
/// the terminal grid metrics. Color families and symbol-only families (which
/// lack basic ASCII coverage) are skipped; when no loaded family covers basic
/// ASCII, returns `None` so the embedded fallback font defines the grid.
fn primary_metrics_family(fonts: &FontSet) -> Option<FamilyVariants> {
    fonts.families.iter().copied().find(|family| {
        let Some(regular_face) = fonts.face(family.regular) else {
            return false;
        };
        if regular_face.is_color_hint {
            return false;
        }
        regular_face
            .load()
            .is_some_and(|loaded| !loaded.is_color && covers_basic_ascii(&loaded))
    })
}

/// Derive terminal cell metrics from the primary non-color text family (its
/// loaded style variants), falling back to the embedded font when no non-color
/// ASCII family is loaded. Fallback families, symbol-only faces, and the
/// embedded fallback are excluded when a primary text family is present so
/// their metrics cannot inflate cell height or shift the baseline.
pub(crate) fn font_system_metrics(
    fonts: &FontSet,
    final_font: &LoadedFont,
    font_size: f32,
) -> ScaledCellMetrics {
    if let Some(family) = primary_metrics_family(fonts) {
        let metrics = [
            Some(family.regular),
            family.bold,
            family.italic,
            family.bold_italic,
        ]
        .into_iter()
        .flatten()
        .filter_map(|id| fonts.face(id))
        .filter(|face| !face.is_color_hint)
        .filter_map(|face| face.load())
        .filter(|loaded| !loaded.is_color)
        .map(|loaded| scaled_font_metrics(&loaded, font_size));
        return aggregate_cell_metrics(metrics);
    }

    aggregate_cell_metrics(std::iter::once(scaled_font_metrics(final_font, font_size)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::FontId;
    use crate::loader::LazyFontFace;
    use crate::loader::load_font;

    fn patched_fairfax_hhea(
        ascender: i16,
        descender: i16,
        line_gap: i16,
    ) -> Arc<Vec<u8>> {
        let mut data = crate::FAIRFAX_HD.to_vec();
        let font = read_fonts::FontRef::new(&data).unwrap();
        let hhea = font.hhea().unwrap();
        let offset = hhea.offset_data().as_bytes().as_ptr() as usize - data.as_ptr() as usize;
        data[offset + 4..offset + 6].copy_from_slice(&ascender.to_be_bytes());
        data[offset + 6..offset + 8].copy_from_slice(&descender.to_be_bytes());
        data[offset + 8..offset + 10].copy_from_slice(&line_gap.to_be_bytes());
        Arc::new(data)
    }

    #[test]
    fn scaled_font_metrics_splits_line_gap_evenly_as_half_leading() {
        let data = patched_fairfax_hhea(720, -480, 240);
        let loaded = load_font(data, 0, false, false).unwrap();
        let metrics = scaled_font_metrics(&loaded, 24.0);

        // Fairfax HD has upem=1200, so 24.0 / 1200 = 0.02 px per font unit:
        // ascent=14.4, descent=9.6, line_gap=4.8 -> height=29,
        // baseline=14.4+2.4=16.8.
        assert_eq!(metrics.cell_height, 29);
        assert!((metrics.ascent - 16.8).abs() < 1e-4);
    }

    #[test]
    fn font_system_metrics_uses_primary_non_color_family_without_fallback_inflation() {
        let primary_data = patched_fairfax_hhea(900, -300, 0);
        let tall_fallback_data = patched_fairfax_hhea(600, -600, 300);
        let nerd_data = patched_fairfax_hhea(1100, -500, 100);
        let final_font = load_font(patched_fairfax_hhea(1050, -450, 0), 0, false, false).unwrap();
        let primary_loaded = load_font(primary_data.clone(), 0, false, false).unwrap();
        let expected = scaled_font_metrics(&primary_loaded, 24.0);

        let fonts = FontSet {
            faces: vec![
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(primary_data.clone()),
                    0,
                    false,
                    false,
                    false,
                )),
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(tall_fallback_data),
                    0,
                    false,
                    false,
                    false,
                )),
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(nerd_data),
                    0,
                    false,
                    false,
                    false,
                )),
            ],
            families: vec![
                FamilyVariants {
                    regular: FontId::Face(0),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
                FamilyVariants {
                    regular: FontId::Face(1),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
            ],
            nerd_symbol: Some(FontId::Face(2)),
            ..Default::default()
        };

        assert_eq!(font_system_metrics(&fonts, &final_font, 24.0), expected);

        // When the first family is a color font, metrics skip it and use the
        // first non-color ASCII family instead.
        let color_first = FontSet {
            faces: vec![
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(Arc::new(
                        include_bytes!("../resources/fonts/colr-clip-test.ttf").to_vec(),
                    )),
                    0,
                    true,
                    false,
                    false,
                )),
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(primary_data),
                    0,
                    false,
                    false,
                    false,
                )),
            ],
            families: vec![
                FamilyVariants {
                    regular: FontId::Face(0),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
                FamilyVariants {
                    regular: FontId::Face(1),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            font_system_metrics(&color_first, &final_font, 24.0),
            expected
        );

        // When no non-color ASCII family is present, metrics fall back to
        // final_font.
        let empty = FontSet::default();
        assert_eq!(
            font_system_metrics(&empty, &final_font, 24.0),
            scaled_font_metrics(&final_font, 24.0)
        );
    }

    #[test]
    fn configured_symbol_only_families_do_not_define_grid_metrics() {
        let final_font = load_font(patched_fairfax_hhea(900, -300, 0), 0, false, false).unwrap();

        // Dedicated symbol-only families (covering no ASCII text) configured
        // ahead of a text font must all be skipped for grid metrics, even when
        // multiple symbol families precede the text font and only the first is
        // stored in `fonts.nerd_symbol`.
        let mut symbol_data =
            include_bytes!("../resources/fonts/fallback-ligature-test.ttc").to_vec();
        {
            let font = read_fonts::FontRef::from_index(&symbol_data, 0).unwrap();
            let hhea = font.hhea().unwrap();
            let offset =
                hhea.offset_data().as_bytes().as_ptr() as usize - symbol_data.as_ptr() as usize;
            symbol_data[offset + 4..offset + 6].copy_from_slice(&1400_i16.to_be_bytes());
            symbol_data[offset + 6..offset + 8].copy_from_slice(&(-600_i16).to_be_bytes());
        }
        let symbol_data = Arc::new(symbol_data);
        let text_data = patched_fairfax_hhea(900, -300, 0);
        let expected_text = scaled_font_metrics(
            &load_font(text_data.clone(), 0, false, false).unwrap(),
            24.0,
        );

        let two_symbols_first = FontSet {
            faces: vec![
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(symbol_data.clone()),
                    0,
                    false,
                    false,
                    false,
                )),
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(symbol_data),
                    0,
                    false,
                    false,
                    false,
                )),
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(text_data.clone()),
                    0,
                    false,
                    false,
                    false,
                )),
            ],
            families: vec![
                FamilyVariants {
                    regular: FontId::Face(0),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
                FamilyVariants {
                    regular: FontId::Face(1),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
                FamilyVariants {
                    regular: FontId::Face(2),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
            ],
            nerd_symbol: Some(FontId::Face(0)),
            ..Default::default()
        };
        assert_eq!(
            font_system_metrics(&two_symbols_first, &final_font, 24.0),
            expected_text
        );

        // A patched Nerd Font that covers ASCII text (such as FiraCode Nerd
        // Font Mono) remains the primary metrics source when configured first.
        let patched_nerd_data = patched_fairfax_hhea(1020, -300, 0);
        let expected_patched = scaled_font_metrics(
            &load_font(patched_nerd_data.clone(), 0, false, false).unwrap(),
            24.0,
        );
        let patched_first = FontSet {
            faces: vec![
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(patched_nerd_data),
                    0,
                    false,
                    false,
                    false,
                )),
                Arc::new(LazyFontFace::new(
                    fontdb::Source::Binary(text_data),
                    0,
                    false,
                    false,
                    false,
                )),
            ],
            families: vec![
                FamilyVariants {
                    regular: FontId::Face(0),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
                FamilyVariants {
                    regular: FontId::Face(1),
                    bold: None,
                    italic: None,
                    bold_italic: None,
                },
            ],
            nerd_symbol: Some(FontId::Face(0)),
            ..Default::default()
        };
        assert_eq!(
            font_system_metrics(&patched_first, &final_font, 24.0),
            expected_patched
        );
    }
}

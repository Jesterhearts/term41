use std::sync::Arc;

use font41::FontSystem;
use font41::GlyphCacheKey;
use font41::GlyphRasterRequest;
use font41::RasterizedGlyph;

const GLYPH_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHED_BITMAP_BYTES: usize = 64 * 1024;

pub(super) struct CachedGlyph {
    raster: RasterizedGlyph,
    pub(super) ink_rows: Option<(u32, u32)>,
}

impl std::ops::Deref for CachedGlyph {
    type Target = RasterizedGlyph;

    fn deref(&self) -> &Self::Target {
        &self.raster
    }
}

pub(super) struct GlyphCache {
    rasters: lru::LruCache<GlyphCacheKey, Arc<CachedGlyph>>,
    bytes: usize,
}

impl GlyphCache {
    pub(super) fn new() -> Self {
        Self {
            rasters: lru::LruCache::unbounded(),
            bytes: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.rasters.clear();
        self.bytes = 0;
    }

    pub(super) fn clear_downloaded(&mut self) {
        let keys: Vec<_> = self
            .rasters
            .iter()
            .filter_map(|(key, _)| key.uses_downloaded_glyphs().then_some(*key))
            .collect();
        for key in keys {
            let glyph = self.rasters.pop(&key).unwrap();
            self.bytes -= glyph_cache_cost(&glyph);
        }
    }

    pub(super) fn get_or_rasterize(
        &mut self,
        fonts: &FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> Arc<CachedGlyph> {
        let key = request.cache_key(fonts);
        if let Some(glyph) = self.rasters.get(&key) {
            return glyph.clone();
        }

        let raster = request.rasterize(fonts);
        let ink_rows = if key.uses_downloaded_glyphs() {
            None
        } else {
            raster.ink_rows()
        };
        let glyph = Arc::new(CachedGlyph { raster, ink_rows });
        self.insert_miss(key, &glyph);
        glyph
    }

    fn insert_miss(
        &mut self,
        key: GlyphCacheKey,
        glyph: &Arc<CachedGlyph>,
    ) {
        debug_assert!(!self.rasters.contains(&key));
        if glyph.bitmap.capacity() > MAX_CACHED_BITMAP_BYTES {
            return;
        }
        let cost = glyph_cache_cost(glyph);
        while self.bytes + cost > GLYPH_CACHE_BYTES {
            let (_, oldest) = self.rasters.pop_lru().unwrap();
            self.bytes -= glyph_cache_cost(&oldest);
        }
        self.rasters.put(key, glyph.clone());
        self.bytes += cost;
    }
}

fn glyph_cache_cost(glyph: &CachedGlyph) -> usize {
    // Charge for the raster and its entry even for empty bitmaps. The fixed
    // charge estimates the key, reference counts, list links and table slots.
    glyph.bitmap.capacity()
        + size_of::<CachedGlyph>()
        + size_of::<GlyphCacheKey>()
        + size_of::<[usize; 8]>()
}

#[cfg(test)]
mod tests {
    use font41::attrs::CellAttrs;
    use palette::Srgb;
    use renderer41::layout::FrameLayout;
    use renderer41::text::collect_row_glyphs;
    use terminal41::LineAttr;

    use super::super::Painter;
    use super::super::chrome::paint_status_line_chrome;
    use super::super::tab_bar::paint_tab_label;
    use super::super::tests::test_snapshot;
    use super::*;

    fn request(glyph_id: u16) -> GlyphRasterRequest<'static> {
        GlyphRasterRequest {
            font_id: font41::FontId::EmbeddedFallback,
            glyph_id,
            cells_wide: 1,
            synthetic_bold: false,
            drcs: None,
            foreground: [0; 3],
            x_scale: 1.0,
            raster_scale: [1.0; 2],
        }
    }

    #[test]
    fn registered_color_glyphs_cache_each_foreground() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(terminal41::test_support::FOREGROUND_SQUARE);
        let glyphs = term.drcs_render_glyphs();
        let ctx = font41::DrcsContext {
            geometry: font41::DrcsGeometryClass::Col80Line24,
            glyphs: &glyphs,
        };
        let mut fonts = FontSystem::embedded(16., 1);
        let row =
            fonts.shape_row_with_drcs(&["\u{100000}".into()], &[CellAttrs::empty()], Some(ctx));
        let mut cache = GlyphCache::new();
        let mut lookup = |rgb| {
            cache.get_or_rasterize(
                &fonts,
                GlyphRasterRequest {
                    drcs: Some(ctx),
                    ..GlyphRasterRequest::unscaled(&row[0], rgb)
                },
            )
        };
        let red = lookup([255, 0, 0]);
        let blue = lookup([0, 0, 255]);
        assert!(red.is_color && blue.is_color);
        assert_eq!(&red.bitmap[..4], &[255, 0, 0, 255]);
        assert_eq!(&blue.bitmap[..4], &[0, 0, 255, 255]);
        assert!(Arc::ptr_eq(&red, &lookup([255, 0, 0])));
    }

    #[test]
    fn downloaded_font_edits_keep_ordinary_terminal_and_chrome_rasters() {
        use terminal41::test_support::FOREGROUND_SQUARE;
        use terminal41::test_support::TestTerm;

        let fonts = FontSystem::embedded(16.0, 1);
        let now = utils41::Instant::now();
        let (width, height) = (4 * fonts.cell_width(), 2 * fonts.cell_height());
        let mut term = TestTerm::new(4, 2, 0, fonts.cell_height(), fonts.cell_width());
        term.process(FOREGROUND_SQUARE);
        term.process(b"\x1b[?25l");
        term.process("A\u{100000}".as_bytes());
        let mut painter = Painter::terminal(fonts, now);
        let paint = |painter: &mut Painter, term: &mut TestTerm| {
            let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let mut pixels = vec![0; (width * height) as usize];
            painter
                .paint(
                    &mut pixels,
                    width,
                    height,
                    output.read().as_ref().clone(),
                    vec![],
                    now,
                )
                .unwrap();
            paint_tab_label(
                &mut painter.font_system,
                &mut painter.glyph_cache,
                &mut pixels,
                width as usize,
                height as usize,
                "Z",
                CellAttrs::empty(),
                0.0,
                None,
                0.0,
                Srgb::new(255, 255, 255),
            );
            pixels
        };

        let before = paint(&mut painter, &mut term);
        let rasters: Vec<_> = painter
            .glyph_cache
            .rasters
            .iter()
            .map(|(key, raster)| (*key, raster.clone()))
            .collect();
        assert!(
            rasters
                .iter()
                .filter(|(key, _)| !key.uses_downloaded_glyphs())
                .count()
                >= 2
        );
        assert_eq!(
            rasters
                .iter()
                .filter(|(key, _)| key.uses_downloaded_glyphs())
                .count(),
            1
        );

        let edit = std::str::from_utf8(FOREGROUND_SQUARE)
            .unwrap()
            .replace("reply=0;", "reply=0;pad=0.25,0,0,0;");
        term.process(edit.as_bytes());
        assert!(paint(&mut painter, &mut term) != before);
        for (key, raster) in rasters {
            let retained = painter.glyph_cache.rasters.peek(&key).unwrap();
            assert_eq!(
                Arc::ptr_eq(&raster, retained),
                !key.uses_downloaded_glyphs()
            );
        }
    }

    #[test]
    fn target_resolution_axes_have_distinct_software_cache_entries() {
        let mut fonts = FontSystem::embedded(16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let mut cache = GlyphCache::new();
        let mut lookup = |raster_scale| {
            cache.get_or_rasterize(
                &fonts,
                GlyphRasterRequest {
                    raster_scale,
                    ..GlyphRasterRequest::unscaled(&glyph, [0; 3])
                },
            )
        };
        let natural = lookup([1.0; 2]);
        let wide = lookup([2.0, 1.0]);
        let tall = lookup([1.0, 2.0]);
        let doubled = lookup([2.0; 2]);
        assert!(wide.width > natural.width);
        assert_eq!(wide.height, natural.height);
        assert_eq!(tall.width, natural.width);
        assert!(tall.height > natural.height);
        assert_eq!(doubled.width, wide.width);
        assert_eq!(doubled.height, tall.height);
        for (scale, raster) in [
            ([1.0; 2], &natural),
            ([2.0, 1.0], &wide),
            ([1.0, 2.0], &tall),
            ([2.0; 2], &doubled),
        ] {
            assert!(Arc::ptr_eq(raster, &lookup(scale)));
        }
        let chrome = cache.get_or_rasterize(&fonts, GlyphRasterRequest::unscaled(&glyph, [0; 3]));
        assert!(Arc::ptr_eq(&natural, &chrome));
        assert_eq!(cache.rasters.len(), 4);
    }

    #[test]
    fn double_height_halves_share_a_target_resolution_software_raster() {
        let mut fonts = FontSystem::embedded(16.0, 2);
        let mut snap = test_snapshot(2, 2, &[0, 1]);
        let mut cache = GlyphCache::new();
        let mut rasters = Vec::new();
        for (index, line_attr) in [LineAttr::DoubleHeightTop, LineAttr::DoubleHeightBottom]
            .into_iter()
            .enumerate()
        {
            let row = Arc::make_mut(&mut snap.rows[index]);
            row.cells[0] = "H".into();
            row.line_attr = line_attr;
            let glyph = collect_row_glyphs(
                &mut fonts,
                &snap,
                &snap.rows[index],
                index as u32,
                1,
                None,
                false,
                false,
            )
            .remove(0);
            assert_eq!(glyph.raster_scale(), [2.0; 2]);
            rasters.push(cache.get_or_rasterize(&fonts, glyph.raster_request(None)));
        }
        assert!(Arc::ptr_eq(&rasters[0], &rasters[1]));
        assert_eq!(cache.rasters.len(), 1);
    }

    #[test]
    fn fitted_outline_has_a_distinct_software_cache_entry() {
        let mut fonts = FontSystem::embedded(16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let mut cache = GlyphCache::new();
        let mut lookup = |scale| {
            cache.get_or_rasterize(
                &fonts,
                GlyphRasterRequest {
                    x_scale: scale,
                    ..GlyphRasterRequest::unscaled(&glyph, [0; 3])
                },
            )
        };
        let natural = lookup(1.0);
        let fitted = lookup(0.5);
        assert!(fitted.width < natural.width);
        assert_eq!(fitted.height, natural.height);
        assert!(Arc::ptr_eq(&natural, &lookup(1.0)));
        assert!(Arc::ptr_eq(&fitted, &lookup(0.5)));
    }

    #[test]
    fn synthetic_bold_has_a_distinct_software_cache_entry() {
        let mut fonts = FontSystem::embedded(16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let mut cache = GlyphCache::new();
        let mut lookup = |bold| {
            cache.get_or_rasterize(
                &fonts,
                GlyphRasterRequest {
                    cells_wide: 1,
                    synthetic_bold: bold,
                    ..GlyphRasterRequest::unscaled(&glyph, [0; 3])
                },
            )
        };
        let regular = lookup(false);
        let bold = lookup(true);
        assert_ne!(regular.bitmap, bold.bitmap);
        assert!(Arc::ptr_eq(&regular, &lookup(false)));
        assert!(Arc::ptr_eq(&bold, &lookup(true)));
    }

    #[test]
    fn painting_the_status_line_reuses_the_marker_raster() {
        let mut snap = test_snapshot(4, 1, &[0, 1]);
        snap.total_rows = 2;
        snap.status_line_row = Some(1);
        let mut fonts = FontSystem::embedded(18.0, 1);
        let mut cache = GlyphCache::new();
        let layout = FrameLayout::for_snapshot(&fonts, 12, false, 48, &snap);
        let mut pixels = [0; 64 * 48];
        let mut paint = |cache: &mut GlyphCache| {
            paint_status_line_chrome(
                &mut fonts,
                cache,
                &snap,
                &mut pixels,
                64,
                48,
                &layout,
                crate::startup::alpha::SurfaceAlpha::Opaque,
            );
        };
        paint(&mut cache);
        assert_eq!(cache.rasters.len(), 1);
        let first = cache.rasters.peek_lru().unwrap().1.clone();
        paint(&mut cache);
        assert_eq!(cache.rasters.len(), 1);
        assert!(Arc::ptr_eq(&first, cache.rasters.peek_lru().unwrap().1));
    }

    #[test]
    fn identical_tab_labels_reuse_rasters_and_keep_the_same_pixels() {
        let mut fonts = FontSystem::embedded(18.0, 1);
        let mut cache = GlyphCache::new();
        let paint = |fonts: &mut FontSystem, cache: &mut GlyphCache| {
            let mut pixels = [0; 128 * 48];
            paint_tab_label(
                fonts,
                cache,
                &mut pixels,
                128,
                48,
                "AAAA",
                CellAttrs::empty(),
                0.0,
                None,
                0.0,
                Srgb::new(255, 255, 255),
            );
            pixels
        };
        let first = paint(&mut fonts, &mut cache);
        let raster = cache.rasters.peek_lru().unwrap().1.clone();
        let repeated = paint(&mut fonts, &mut cache);
        assert!(std::sync::Arc::ptr_eq(
            &raster,
            cache.rasters.peek_lru().unwrap().1
        ));
        assert_eq!(first, repeated);

        fonts.set_scale_factor(1.5);
        cache.clear();
        assert_ne!(first, paint(&mut fonts, &mut cache));
        assert!(!std::sync::Arc::ptr_eq(
            &raster,
            cache.rasters.peek_lru().unwrap().1
        ));
    }

    #[test]
    fn a_working_set_of_513_glyphs_stays_cached() {
        let fonts = FontSystem::embedded(18.0, 1);
        let mut cache = GlyphCache::new();
        let glyphs: Vec<_> = (1..2000)
            .filter_map(|id| {
                let glyph = cache.get_or_rasterize(&fonts, request(id));
                (!glyph.bitmap.is_empty()).then_some((id, glyph))
            })
            .take(513)
            .collect();
        assert_eq!(glyphs.len(), 513);
        for _ in 0..2 {
            for (id, glyph) in &glyphs {
                let again = cache.get_or_rasterize(&fonts, request(*id));
                assert!(
                    Arc::ptr_eq(glyph, &again),
                    "glyph {id} was rasterized again"
                );
            }
        }
    }

    #[test]
    fn a_cold_glyph_evicts_the_oldest_raster_at_the_byte_limit() {
        let glyph = Arc::new(CachedGlyph {
            raster: RasterizedGlyph {
                bitmap: vec![0; MAX_CACHED_BITMAP_BYTES],
                width: 128,
                height: 128,
                bearing_x: 0,
                bearing_y: 0,
                is_color: false,
            },
            ink_rows: None,
        });
        let fonts = FontSystem::embedded(18.0, 1);
        let mut cache = GlyphCache::new();
        let key = |id| request(id).cache_key(&fonts);
        let capacity = (GLYPH_CACHE_BYTES / glyph_cache_cost(&glyph)) as u16;
        for id in 0..capacity {
            cache.insert_miss(key(id), &glyph);
        }
        assert!(cache.rasters.get(&key(0)).is_some());
        cache.insert_miss(key(capacity), &glyph);
        assert_eq!(cache.rasters.len(), usize::from(capacity));
        assert!(cache.rasters.peek(&key(0)).is_some());
        assert!(cache.rasters.peek(&key(1)).is_none());
        assert!(cache.bytes <= GLYPH_CACHE_BYTES);
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }
}

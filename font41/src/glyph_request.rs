use crate::DrcsContext;
use crate::DrcsGeometryClass;
use crate::FontId;
use crate::FontSystem;
use crate::RasterizedGlyph;
use crate::ShapedGlyph;
use crate::rasterize::rasterize_glyph;

/// Inputs shared by glyph cache lookup and rasterization.
#[derive(Clone, Copy)]
pub struct GlyphRasterRequest<'a> {
    pub font_id: FontId,
    pub glyph_id: u16,
    pub cells_wide: u8,
    /// Thicken the raster when shaping could not select a bold face.
    pub synthetic_bold: bool,
    pub drcs: Option<DrcsContext<'a>>,
    pub foreground: [u8; 3],
    pub x_scale: f32,
    pub raster_scale: [f32; 2],
}

/// Identifies a raster within one font generation and DRCS definition set.
/// Caches must invalidate entries when the applicable fonts change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphCacheKey {
    font_id: FontId,
    glyph_id: u16,
    // Color glyphs use the cluster's cell span to size their bitmaps.
    cells_wide: u8,
    synthetic_bold: bool,
    drcs_geometry: Option<DrcsGeometryClass>,
    foreground: Option<[u8; 3]>,
    x_scale_bits: u32,
    raster_scale_bits: [u32; 2],
}

impl GlyphCacheKey {
    pub fn is_drcs(self) -> bool {
        self.font_id == FontId::Drcs
    }

    /// Whether replacing the session's downloaded definitions invalidates this
    /// key.
    pub fn uses_downloaded_glyphs(self) -> bool {
        matches!(self.font_id, FontId::Drcs | FontId::Glossary)
    }
}

impl<'a> GlyphRasterRequest<'a> {
    pub fn unscaled(
        glyph: &ShapedGlyph,
        foreground: [u8; 3],
    ) -> Self {
        Self {
            font_id: glyph.font_id,
            glyph_id: glyph.glyph_id,
            cells_wide: glyph.cells_wide,
            synthetic_bold: false,
            drcs: None,
            foreground,
            x_scale: glyph.x_scale,
            raster_scale: [1.0; 2],
        }
    }

    pub fn drcs_context(self) -> Option<DrcsContext<'a>> {
        self.drcs.filter(|_| self.font_id == FontId::Drcs)
    }

    pub fn cache_key(
        self,
        fonts: &FontSystem,
    ) -> GlyphCacheKey {
        GlyphCacheKey {
            font_id: self.font_id,
            glyph_id: self.glyph_id,
            cells_wide: self.cells_wide,
            synthetic_bold: self.synthetic_bold,
            drcs_geometry: self.drcs_context().map(|context| context.geometry),
            foreground: if self.font_id == FontId::Glossary {
                self.drcs
                    .and_then(|context| crate::glyph::lookup(context.glyphs, self.glyph_id))
                    .filter(|glyph| glyph.uses_foreground())
                    .map(|_| self.foreground)
            } else {
                fonts.colr_foreground(self.font_id, self.foreground)
            },
            x_scale_bits: self.x_scale.to_bits(),
            raster_scale_bits: self.raster_scale.map(f32::to_bits),
        }
    }

    pub fn rasterize(
        self,
        fonts: &FontSystem,
    ) -> RasterizedGlyph {
        rasterize_glyph(&fonts.snapshot, &fonts.display, self)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::DrcsGlyphMap;
    use crate::attrs::CellAttrs;
    use crate::glyph::Glyph;
    use crate::glyph::Placement;
    use crate::glyph::Slot;

    #[test]
    fn raster_request_can_embolden_a_scaled_color_glyph() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.snapshot.final_font = Arc::new(
            crate::loader::load_font(
                Arc::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")),
                0,
                false,
                false,
            )
            .unwrap(),
        );
        let request = GlyphRasterRequest {
            font_id: FontId::EmbeddedFallback,
            glyph_id: 1,
            cells_wide: 2,
            synthetic_bold: true,
            drcs: None,
            foreground: [0, 255, 0],
            x_scale: 1.0,
            raster_scale: [1.5, 2.0],
        };
        let raster = request.rasterize(&fonts);
        let regular = GlyphRasterRequest {
            synthetic_bold: false,
            ..request
        }
        .rasterize(&fonts);
        let unscaled = GlyphRasterRequest {
            raster_scale: [1.0; 2],
            ..request
        }
        .rasterize(&fonts);

        assert!(raster.is_color && regular.is_color);
        assert_ne!(raster.bitmap, regular.bitmap);
        assert!(raster.width > unscaled.width && raster.height > unscaled.height);
    }

    #[test]
    fn glossary_and_drcs_resolve_the_same_id_independently() {
        let fonts = FontSystem::embedded(16.0, 1);
        let slot = Slot::new('\u{100000}').unwrap();
        // A square with one contour of four points and no hinting.
        let square = [
            0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0x31, 0x33, 0x35, 0x23, 100, 100, 100,
        ];
        let glyph = Glyph::decode(&square, Placement::default()).unwrap();
        let mut glyphs = DrcsGlyphMap::default();
        Arc::make_mut(&mut glyphs).register(slot, glyph);
        let drcs = DrcsContext {
            geometry: DrcsGeometryClass::Col80Line24,
            glyphs: &glyphs,
        };
        let request = GlyphRasterRequest {
            font_id: FontId::Glossary,
            glyph_id: slot.id(),
            cells_wide: 2,
            synthetic_bold: false,
            drcs: Some(drcs),
            foreground: [0; 3],
            x_scale: 1.0,
            raster_scale: [2.0, 1.0],
        };
        let raster = request.rasterize(&fonts);
        assert_eq!(raster.width, fonts.cell_width() * 4);
        assert!(raster.ink_rows().is_some());
        let taller = GlyphRasterRequest {
            drcs: Some(DrcsContext {
                geometry: DrcsGeometryClass::Col80Line36,
                ..drcs
            }),
            ..request
        };
        assert_eq!(request.cache_key(&fonts), taller.cache_key(&fonts));
        assert_eq!(raster.bitmap, taller.rasterize(&fonts).bitmap);
        assert!(request.cache_key(&fonts).uses_downloaded_glyphs());
        let dec = GlyphRasterRequest {
            font_id: FontId::Drcs,
            ..request
        };
        assert_ne!(dec.cache_key(&fonts), request.cache_key(&fonts));
        assert!(dec.rasterize(&fonts).bitmap.is_empty());
    }

    #[test]
    fn raster_key_distinguishes_identity_span_style_and_scale() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let request = GlyphRasterRequest::unscaled(&glyph, [0; 3]);
        let key = request.cache_key(&fonts);
        for changed in [
            GlyphRasterRequest {
                font_id: FontId::Drcs,
                ..request
            },
            GlyphRasterRequest {
                glyph_id: glyph.glyph_id + 1,
                ..request
            },
            GlyphRasterRequest {
                cells_wide: 2,
                ..request
            },
            GlyphRasterRequest {
                synthetic_bold: true,
                ..request
            },
            GlyphRasterRequest {
                x_scale: 0.5,
                ..request
            },
            GlyphRasterRequest {
                raster_scale: [2.0, 1.0],
                ..request
            },
            GlyphRasterRequest {
                raster_scale: [1.0, 2.0],
                ..request
            },
        ] {
            assert_ne!(key, changed.cache_key(&fonts));
        }
    }

    #[test]
    fn raster_key_uses_foreground_only_for_fonts_that_paint_with_it() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let black = GlyphRasterRequest::unscaled(&glyph, [0; 3]);
        let white = GlyphRasterRequest {
            foreground: [255; 3],
            ..black
        };
        assert_eq!(black.cache_key(&fonts), white.cache_key(&fonts));

        let color_font = crate::loader::load_font(
            Arc::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")),
            0,
            false,
            false,
        )
        .unwrap();
        fonts.snapshot.final_font = Arc::new(color_font);
        assert_ne!(black.cache_key(&fonts), white.cache_key(&fonts));
    }

    #[test]
    fn downloaded_glyphs_do_not_inherit_embedded_face_properties() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.snapshot.final_font = Arc::new(
            crate::loader::load_font(
                Arc::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")),
                0,
                true,
                true,
            )
            .unwrap(),
        );
        let embedded = FontId::EmbeddedFallback;
        assert!(fonts.font_is_bold(embedded));
        assert!(fonts.font_is_italic(embedded));
        assert!(fonts.font_is_color(embedded));
        assert!(fonts.colr_foreground(embedded, [255; 3]).is_some());
        for id in [FontId::Drcs, FontId::Glossary] {
            assert!(!fonts.font_is_bold(id));
            assert!(!fonts.font_is_italic(id));
            assert!(!fonts.font_is_color(id));
            assert!(!fonts.needs_synthetic_bold(id));
            assert!(fonts.colr_foreground(id, [255; 3]).is_none());
        }
    }

    #[test]
    fn raster_key_includes_drcs_geometry_only_for_downloaded_glyphs() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let glyphs = DrcsGlyphMap::default();
        let context = DrcsContext {
            geometry: DrcsGeometryClass::Col80Line24,
            glyphs: &glyphs,
        };
        let outline = GlyphRasterRequest::unscaled(&glyph, [0; 3]);
        let with_context = GlyphRasterRequest {
            drcs: Some(context),
            ..outline
        };
        assert!(with_context.drcs_context().is_none());
        assert_eq!(outline.cache_key(&fonts), with_context.cache_key(&fonts));

        let downloadable = GlyphRasterRequest {
            font_id: FontId::Drcs,
            ..with_context
        };
        let key = downloadable.cache_key(&fonts);
        assert!(key.is_drcs());
        assert_eq!(
            downloadable.drcs_context().unwrap().geometry,
            context.geometry
        );
        let taller = GlyphRasterRequest {
            drcs: Some(DrcsContext {
                geometry: DrcsGeometryClass::Col80Line36,
                ..context
            }),
            ..downloadable
        };
        assert_ne!(key, taller.cache_key(&fonts));
    }
}

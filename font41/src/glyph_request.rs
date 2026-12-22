use crate::DRCS_FONT_INDEX;
use crate::DrcsContext;
use crate::DrcsGeometryClass;
use crate::FontSystem;
use crate::RasterizedGlyph;
use crate::ShapedGlyph;

/// Inputs shared by glyph cache lookup and rasterization.
#[derive(Clone, Copy)]
pub struct GlyphRasterRequest<'a> {
    pub font_index: usize,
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
    font_index: usize,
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
        self.font_index == DRCS_FONT_INDEX
    }
}

impl<'a> GlyphRasterRequest<'a> {
    pub fn unscaled(
        glyph: &ShapedGlyph,
        foreground: [u8; 3],
    ) -> Self {
        Self {
            font_index: glyph.font_index,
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
        self.drcs.filter(|_| self.font_index == DRCS_FONT_INDEX)
    }

    pub fn cache_key(
        self,
        fonts: &FontSystem,
    ) -> GlyphCacheKey {
        GlyphCacheKey {
            font_index: self.font_index,
            glyph_id: self.glyph_id,
            cells_wide: self.cells_wide,
            synthetic_bold: self.synthetic_bold,
            drcs_geometry: self.drcs_context().map(|context| context.geometry),
            foreground: if let Some(context) = self.drcs_context() {
                crate::glyph::Slot::from_id(self.glyph_id)
                    .and_then(|slot| context.glyphs.registration(slot))
                    .filter(|glyph| glyph.uses_foreground())
                    .map(|_| self.foreground)
            } else {
                fonts.colr_foreground(self.font_index, self.foreground)
            },
            x_scale_bits: self.x_scale.to_bits(),
            raster_scale_bits: self.raster_scale.map(f32::to_bits),
        }
    }

    pub fn rasterize(
        self,
        fonts: &FontSystem,
    ) -> RasterizedGlyph {
        fonts.rasterize_styled_glyph_with_scale(
            self.font_index,
            self.glyph_id,
            u32::from(self.cells_wide),
            self.drcs_context(),
            self.foreground,
            self.synthetic_bold,
            self.x_scale,
            self.raster_scale,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::DrcsGlyphMap;
    use crate::attrs::CellAttrs;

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
                font_index: DRCS_FONT_INDEX,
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
        fonts.final_font = Arc::new(color_font);
        assert_ne!(black.cache_key(&fonts), white.cache_key(&fonts));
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
            font_index: DRCS_FONT_INDEX,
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

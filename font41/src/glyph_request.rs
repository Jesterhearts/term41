use crate::DRCS_FONT_INDEX;
use crate::DrcsContext;
use crate::DrcsGeometryClass;
use crate::FontSystem;
use crate::RasterizedGlyph;
use crate::ShapedGlyph;
use crate::rasterize::rasterize_glyph;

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

/// The rasterizer also accepts spans from the public `FontSystem` methods,
/// which are wider than the spans in shaped glyphs.
pub(crate) struct RasterRequest<'a> {
    pub(crate) font_index: usize,
    pub(crate) glyph_id: u16,
    pub(crate) cells_wide: u32,
    pub(crate) synthetic_bold: bool,
    pub(crate) drcs: Option<DrcsContext<'a>>,
    pub(crate) foreground: [u8; 3],
    pub(crate) x_scale: f32,
    pub(crate) raster_scale: [f32; 2],
}

impl<'a> From<GlyphRasterRequest<'a>> for RasterRequest<'a> {
    fn from(request: GlyphRasterRequest<'a>) -> Self {
        Self {
            font_index: request.font_index,
            glyph_id: request.glyph_id,
            cells_wide: u32::from(request.cells_wide),
            synthetic_bold: request.synthetic_bold,
            drcs: request.drcs_context(),
            foreground: request.foreground,
            x_scale: request.x_scale,
            raster_scale: request.raster_scale,
        }
    }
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
        rasterize_glyph(fonts, self.into())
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
    fn raster_request_matches_the_styled_color_api() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.final_font = Arc::new(
            crate::loader::load_font(
                Arc::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")),
                0,
                false,
                false,
            )
            .unwrap(),
        );
        let request = GlyphRasterRequest {
            font_index: fonts.fonts.final_font_index(),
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
        let styled = fonts.rasterize_styled_glyph_with_scale(
            request.font_index,
            request.glyph_id,
            u32::from(request.cells_wide),
            request.drcs,
            request.foreground,
            request.synthetic_bold,
            request.x_scale,
            request.raster_scale,
        );

        assert!(raster.is_color && styled.is_color);
        assert_ne!(raster.bitmap, regular.bitmap);
        assert_eq!(raster.bitmap, styled.bitmap);
        assert_eq!(
            (
                raster.width,
                raster.height,
                raster.bearing_x,
                raster.bearing_y
            ),
            (
                styled.width,
                styled.height,
                styled.bearing_x,
                styled.bearing_y
            )
        );
    }

    #[test]
    fn styled_rasterization_preserves_spans_above_u8() {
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
        let cells_wide = 256;
        let raster = fonts.rasterize_styled_glyph_with_scale(
            DRCS_FONT_INDEX,
            slot.id(),
            cells_wide,
            Some(drcs),
            [0; 3],
            false,
            1.0,
            [0.25, 1.0],
        );

        assert_eq!(raster.width, fonts.cell_width * cells_wide / 4);
        assert!(raster.ink_rows().is_some());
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

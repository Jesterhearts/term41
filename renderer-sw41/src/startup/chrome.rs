use std::sync::Arc;

use font41::FontSystem;
use font41::GlyphRasterRequest;
use palette::Srgb;
use renderer41::layout::FrameLayout;
use renderer41::layout::row_hidden_by_sticky_prompt;
use renderer41::layout::snapshot_row_y;
use renderer41::paint::CachedGlyph;
use renderer41::paint::ChromePaintSink;
use renderer41::paint::ChromeRectMode;
use renderer41::paint::GlyphLookup;
use renderer41::paint::gutter_marker_rect;
use renderer41::paint::gutter_marker_rgb;
use renderer41::text::GlyphPlacement;
use renderer41::text::GlyphRaster;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use super::alpha::SurfaceAlpha;
use super::glyph_cache::CachedGlyph as CachedRaster;
use super::glyph_cache::GlyphCache;
use super::raster::GlyphBlit;
use super::raster::blit_glyph_region_with_alpha;
use super::raster::fill_rect;
use super::raster::fill_rect_rgba;
use super::raster::pixel_span;
use super::raster::rect_i32;

pub(super) struct SwChromeSink<'a> {
    pub(super) glyph_cache: &'a mut GlyphCache,
    pub(super) pixels: &'a mut [u32],
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) surface_alpha: SurfaceAlpha,
}

impl ChromePaintSink for SwChromeSink<'_> {
    type Glyph = Arc<CachedRaster>;

    fn push_rect(
        &mut self,
        (x, y, w, h): (f32, f32, f32, f32),
        color: Srgb<u8>,
        alpha: u8,
        mode: ChromeRectMode,
    ) {
        match mode {
            ChromeRectMode::Alpha => {
                fill_rect_rgba(
                    self.pixels,
                    self.width,
                    self.height,
                    rect_i32(x, y, w, h),
                    color,
                    alpha,
                    self.surface_alpha,
                );
            }
            ChromeRectMode::Replace => {
                fill_rect(
                    self.pixels,
                    self.width,
                    self.height,
                    x as i32,
                    y as i32,
                    w as i32,
                    h as i32,
                    self.surface_alpha.pack_opaque(color),
                );
            }
            ChromeRectMode::ReplacePixelSpan => {
                let (left, span_w) = pixel_span(x, x + w);
                let (top, span_h) = pixel_span(y, y + h);
                fill_rect(
                    self.pixels,
                    self.width,
                    self.height,
                    left,
                    top,
                    span_w,
                    span_h,
                    self.surface_alpha.pack_opaque(color),
                );
            }
        }
    }

    fn lookup_glyph(
        &mut self,
        fonts: &mut FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> GlyphLookup<Self::Glyph> {
        let raster = self.glyph_cache.get_or_rasterize(fonts, request);
        if raster.width == 0 || raster.height == 0 {
            return GlyphLookup::Empty;
        }
        GlyphLookup::Ready(CachedGlyph {
            raster: GlyphRaster {
                size: [raster.width, raster.height],
                bearing: [raster.bearing_x, raster.bearing_y],
                ink_rows: raster.ink_rows,
                is_color: raster.is_color,
            },
            glyph: raster,
        })
    }

    fn push_glyph(
        &mut self,
        raster: &Self::Glyph,
        placement: GlyphPlacement,
        color: Srgb<u8>,
    ) {
        blit_glyph_region_with_alpha(
            self.pixels,
            self.width,
            self.height,
            GlyphBlit {
                x: (placement.x, placement.sample_x),
                y: (placement.y, placement.sample_y),
                sample_bounds: placement.sample_bounds,
                sampling: placement.sampling,
                shear: (0.0, 0.0),
            },
            raster,
            color,
            self.surface_alpha,
        );
    }
}

pub(super) fn paint_status_line_chrome(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: &FrameLayout,
    surface_alpha: SurfaceAlpha,
) {
    let mut sink = SwChromeSink {
        glyph_cache,
        pixels: buffer,
        width,
        height,
        surface_alpha,
    };
    renderer41::paint::paint_status_line_chrome(&mut sink, font_system, snap, width as f32, layout);
}

pub(super) fn paint_gutter_markers(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    layout: &FrameLayout,
    surface_alpha: SurfaceAlpha,
) {
    for row in rows {
        if !row.prompt_start {
            continue;
        }
        if row_hidden_by_sticky_prompt(row, snap, layout) {
            continue;
        }
        let [r, g, b] = gutter_marker_rgb(row.exit_status);
        let row_top = snapshot_row_y(row.screen_row, snap, layout);
        let (x, y, w, h) = gutter_marker_rect(layout.gutter_px, layout.cell_h, row_top);
        fill_rect_rgba(
            buffer,
            width,
            height,
            rect_i32(x, y, w, h),
            Srgb::new(r, g, b),
            255,
            surface_alpha,
        );
    }
}

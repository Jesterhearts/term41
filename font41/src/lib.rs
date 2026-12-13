#![forbid(unsafe_code)]

//! Font discovery, shaping, fallback, and glyph rasterization for `term41`.
//!
//! The renderer asks this crate to shape terminal rows into positioned glyphs
//! and to rasterize individual glyph ids into RGBA bitmaps suitable for the
//! GPU atlas. Font fallback is ordered by user configuration, with embedded
//! Fairfax HD as the final fallback.

use std::collections::HashMap;
use std::sync::Arc;

use harfrust::ShapePlan;
use smol_str::SmolStr;

use crate::attrs::CellAttrs;

/// Per-cell text attribute flags.
pub mod attrs;
mod bitmap;
mod charmap;
mod color_tables;
mod colr;
mod drcs;
mod families;
mod glyph_request;
mod legacy;
pub fn is_cell_graphic(font_index: usize) -> bool {
    font_index == legacy::FONT_INDEX
}
mod loader;
mod metrics;
mod outline;
mod rasterize;
mod shape;
mod svg;

/// The embedded Fairfax HD font (ultimate fallback).
static FAIRFAX_HD: &[u8] = include_bytes!("../resources/fonts/FairfaxHD.ttf");

/// Rasterized glyph data ready for upload to a texture atlas. The bitmap is
/// always RGBA8 (4 bytes per pixel). Outline glyphs encode their coverage
/// into the alpha channel with `rgb = 0`; color glyphs (COLR, emoji bitmaps)
/// encode full colour and set `is_color = true` so the shader samples the
/// atlas directly instead of tinting by the fg colour.
#[derive(Debug, Clone)]
pub struct RasterizedGlyph {
    /// Row-major RGBA8 bitmap.
    pub bitmap: Vec<u8>,
    /// Bitmap width in pixels.
    pub width: u32,
    /// Bitmap height in pixels.
    pub height: u32,
    /// Horizontal bearing from the cell origin to the bitmap origin.
    pub bearing_x: i32,
    /// Vertical bearing from the baseline to the bitmap origin.
    pub bearing_y: i32,
    /// Whether RGB channels carry color and should not be foreground-tinted.
    pub is_color: bool,
}

impl RasterizedGlyph {
    pub fn ink_rows(&self) -> Option<(u32, u32)> {
        if self.width == 0 {
            return None;
        }
        let mut rows = self.bitmap.chunks_exact(self.width as usize * 4);
        let has_ink = |row: &[u8]| row.iter().skip(3).step_by(4).any(|&alpha| alpha != 0);
        let top = rows.position(has_ink)? as u32;
        let bottom = rows
            .rposition(has_ink)
            .map_or(top + 1, |index| top + 2 + index as u32);
        Some((top, bottom))
    }
}

pub use self::drcs::Context as DrcsContext;
pub use self::drcs::FONT_INDEX as DRCS_FONT_INDEX;
pub use self::drcs::GLYPHS_PER_SET as DRCS_GLYPHS_PER_SET;
pub use self::drcs::GeometryClass as DrcsGeometryClass;
pub use self::drcs::GlyphDef as DrcsGlyphDef;
pub use self::drcs::GlyphMap as DrcsGlyphMap;
pub use self::drcs::encode_char as encode_drcs_char;
pub use self::drcs::fills_cell as drcs_fills_cell;
pub use self::glyph_request::GlyphCacheKey;
pub use self::glyph_request::GlyphRasterRequest;

/// A shaped glyph with its position info, ready for rendering.
pub struct ShapedGlyph {
    /// Font-specific glyph id.
    pub glyph_id: u16,
    /// Index into the loaded font list, or a sentinel for synthetic fonts.
    pub font_index: usize,
    /// Terminal column where this glyph's cluster starts.
    pub col: u16,
    /// Number of terminal cells this glyph occupies horizontally. For a ZWJ
    /// ligature the font collapses into a single glyph, this counts all the
    /// cells the ligated cluster claims so colour rasterisers can scale the
    /// emoji to fit its visual footprint instead of squashing it into one cell.
    pub cells_wide: u8,
    pub x_scale: f32,
    /// HarfBuzz horizontal positioning adjustment, in pixels.
    pub x_offset: f32,
    /// Horizontal advance supplied by the shaping font, in pixels.
    pub x_advance: f32,
    /// HarfBuzz vertical positioning adjustment, in pixels.
    pub y_offset: f32,
}

/// Font metrics for resolving ambiguous grapheme widths while writing to a
/// grid.
pub struct GraphemeWidths {
    fonts: FontSystem,
}

impl std::fmt::Debug for GraphemeWidths {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("GraphemeWidths")
            .field("cell_width", &self.fonts.cell_width)
            .finish_non_exhaustive()
    }
}

impl GraphemeWidths {
    /// Whether this resolver can still be used with the given rendering
    /// context.
    pub fn matches(
        &self,
        fonts: &FontSystem,
    ) -> bool {
        Arc::ptr_eq(&self.fonts.fonts, &fonts.fonts)
            && Arc::ptr_eq(&self.fonts.final_font, &fonts.final_font)
            && self.fonts.font_size == fonts.font_size
            && self.fonts.cell_width == fonts.cell_width
    }

    /// Resolve the shaped advance to the nearest one- or two-cell span.
    /// Missing glyphs and unusually long clusters use one cell.
    pub fn columns(
        &mut self,
        text: &str,
        attrs: CellAttrs,
    ) -> usize {
        self.fonts.ambiguous_columns(text, attrs)
    }
}

/// Font system: manages an ordered list of fonts with fallback and plan
/// caching. Families are kept in user-declared order; the first entry is the
/// primary text face, and later entries provide fallback glyphs for cells the
/// primary cannot cover. Each family carries up to four weight/style variants;
/// missing variants degrade to `regular` with synthesis at render time.
pub struct FontSystem {
    final_font: Arc<loader::LoadedFont>,
    fonts: Arc<loader::FontSet>,
    pending_fonts: Option<loader::PendingFonts>,
    fonts_config: Option<String>,

    plan_cache: HashMap<shape::PlanKey, ShapePlan>,
    width_cache: HashMap<(SmolStr, CellAttrs, u32, u32), usize>,
    font_generation: u64,
    /// Current terminal cell width in physical pixels.
    pub cell_width: u32,
    /// Current terminal cell height in physical pixels.
    pub cell_height: u32,
    /// Supersampling factor per axis for outline, COLR, and SVG glyphs.
    pub supersample: u32,
    /// Effective font size after DPI scaling.
    pub font_size: f32,
    ascent: f32,
    /// The user-configured font size before DPI scaling.
    base_font_size: f32,
}

impl FontSystem {
    /// Measure an ambiguous grapheme before fitting the glyph to the grid.
    /// Cache up to 1024 measurements per context, clearing the cache when full.
    /// Clusters longer than 64 bytes use one cell without shaping.
    pub fn ambiguous_columns(
        &mut self,
        text: &str,
        attrs: CellAttrs,
    ) -> usize {
        const MAX_CACHED_WIDTHS: usize = 1024;
        const MAX_MEASURED_BYTES: usize = 64;
        if text.len() > MAX_MEASURED_BYTES {
            return 1;
        }
        let style = attrs & (CellAttrs::BOLD | CellAttrs::ITALIC);
        // Callers can override the public metrics without changing the
        // generation.
        let key = (
            SmolStr::new(text),
            style,
            self.cell_width,
            self.font_size.to_bits(),
        );
        if let Some(&width) = self.width_cache.get(&key) {
            return width;
        }
        let cells = [key.0.clone(), SmolStr::default()];
        let advance: f32 = shape::shape_row(self, &cells, &[style; 2], None, None, false)
            .iter()
            .map(|glyph| glyph.x_advance)
            .sum();
        let width = if advance >= self.cell_width as f32 * 1.5 {
            2
        } else {
            1
        };
        if self.width_cache.len() == MAX_CACHED_WIDTHS {
            self.width_cache.clear();
        }
        self.width_cache.insert(key, width);
        width
    }

    /// Create a font system and start asynchronous system-font loading.
    ///
    /// Until loading completes, shaping falls through to the embedded Fairfax
    /// HD fallback.
    pub fn new(
        fonts_config: Option<String>,
        font_size: f32,
        supersample: u32,
    ) -> Self {
        let pending_fonts = loader::start_background_font_load(fonts_config.clone(), false);
        Self::with_pending_fonts(fonts_config, font_size, supersample, pending_fonts)
    }

    fn with_pending_fonts(
        fonts_config: Option<String>,
        font_size: f32,
        supersample: u32,
        pending_fonts: loader::PendingFonts,
    ) -> Self {
        let final_font = loader::load_font(Arc::new(FAIRFAX_HD), 0, false, false)
            .expect("Failed to load embedded font");

        let mut font_system = Self {
            final_font: Arc::new(final_font),
            fonts: Arc::new(loader::FontSet::default()),
            pending_fonts: Some(pending_fonts),
            fonts_config,
            plan_cache: HashMap::new(),
            width_cache: HashMap::new(),
            font_generation: 0,
            cell_width: 0,
            cell_height: 0,
            font_size,
            ascent: 0.0,
            base_font_size: font_size,
            supersample,
        };
        font_system.recompute_metrics();
        font_system
    }

    /// Create an independent rendering context that shares the current fonts
    /// and any pending discovery work. Each context installs pending fonts at
    /// its own frame boundary; later reloads affect only the reloaded context.
    /// Shaping plans and display metrics remain local to each context.
    pub fn fork(&self) -> Self {
        Self {
            final_font: self.final_font.clone(),
            fonts: self.fonts.clone(),
            pending_fonts: self.pending_fonts.clone(),
            fonts_config: self.fonts_config.clone(),
            plan_cache: HashMap::new(),
            width_cache: HashMap::new(),
            font_generation: self.font_generation,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
            font_size: self.font_size,
            ascent: self.ascent,
            base_font_size: self.base_font_size,
            supersample: self.supersample,
        }
    }

    /// Create a grid width resolver for the installed fonts and current DPI.
    pub fn grapheme_widths(&self) -> GraphemeWidths {
        GraphemeWidths { fonts: self.fork() }
    }

    /// Horizontal bounds of the positioned outline ink, rounded out to raster
    /// pixels.
    pub fn outline_x_bounds(
        &self,
        glyph: &ShapedGlyph,
    ) -> Option<(f32, f32)> {
        if matches!(
            glyph.font_index,
            legacy::FONT_INDEX | drcs::FONT_INDEX | rasterize::MISSING_FONT_INDEX
        ) {
            return None;
        }
        let candidate =
            loader::load_font_candidate(glyph.font_index, &self.fonts, &self.final_font)?;
        let loaded = candidate.as_loaded();
        if loaded.is_color {
            return None;
        }
        let font = loader::loaded_font_ref(loaded).ok()?;
        let scale = self.font_size / loaded.units_per_em;
        let (left, right) = rasterize::outline_raster_x_bounds(
            &font,
            glyph.glyph_id,
            scale,
            glyph.x_scale,
            self.supersample,
        )?;
        Some((left + glyph.x_offset, right + glyph.x_offset))
    }

    /// Apply size and supersampling changes immediately and load any new font
    /// list on a background worker.
    pub fn reload(
        &mut self,
        fonts_config: Option<String>,
        font_size: f32,
        supersample: u32,
    ) {
        if self.fonts_config != fonts_config {
            self.pending_fonts = Some(loader::start_background_font_load(
                fonts_config.clone(),
                true,
            ));
            self.fonts_config = fonts_config;
            self.wake_when_fonts_ready(std::thread::current());
        }
        let scale = self.font_size / self.base_font_size;
        self.base_font_size = font_size;
        self.font_size = font_size * scale;
        self.supersample = supersample;
        self.plan_cache.clear();
        self.font_generation = self.font_generation.wrapping_add(1);
        self.recompute_metrics();
    }

    pub fn wake_when_fonts_ready(
        &self,
        thread: std::thread::Thread,
    ) {
        if let Some(pending) = &self.pending_fonts {
            pending.wake_when_ready(thread);
        }
    }

    /// Cache generation for the installed fonts and their raster settings.
    /// Changes when fonts, scale, or other raster settings change.
    /// Compare generations only within one instance, including after a fork.
    pub fn font_generation(&self) -> u64 {
        self.font_generation
    }

    /// Pull in newly installed background fonts and recompute the aggregate
    /// cell metrics at a frame boundary. Returns true whenever fonts changed,
    /// including replacements with identical metrics. Callers must invalidate
    /// raster caches on true before starting the next frame.
    pub fn sync_loaded_fonts(&mut self) -> bool {
        let Some(pending) = &self.pending_fonts else {
            return false;
        };
        let fonts = if let Some(fonts) = pending.fonts.get() {
            let fonts = fonts.clone();
            self.pending_fonts = None;
            fonts
        } else if let Some(fonts) = pending.cached_fonts.get() {
            fonts.clone()
        } else {
            return false;
        };
        if Arc::ptr_eq(&self.fonts, &fonts) {
            return false;
        }
        self.fonts = fonts;
        self.plan_cache.clear();
        self.font_generation = self.font_generation.wrapping_add(1);
        self.recompute_metrics();
        true
    }

    /// Give initial font discovery time to settle before sizing a new PTY.
    /// The fallback remains available if system font discovery stalls.
    pub fn wait_for_initial_fonts(
        &mut self,
        timeout: std::time::Duration,
    ) {
        if self.pending_fonts.is_none() {
            return;
        }
        let deadline = std::time::Instant::now() + timeout;
        self.wake_when_fonts_ready(std::thread::current());
        while !self.sync_loaded_fonts() {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            std::thread::park_timeout(remaining);
        }
    }

    /// Recompute cell_width, cell_height, and ascent from the largest loaded
    /// font metrics and the current effective font_size. Shared by `new()`,
    /// `reload()`, `sync_loaded_fonts()`, and `set_scale_factor()`.
    fn recompute_metrics(&mut self) {
        // A replacement face can change advances even at identical grid
        // metrics.
        self.width_cache.clear();
        let metrics =
            metrics::font_system_metrics(&self.fonts.faces, &self.final_font, self.font_size);
        self.cell_width = metrics.cell_width;
        self.cell_height = metrics.cell_height;
        self.ascent = metrics.ascent;
    }

    /// Whether `font_index`'s face was loaded as a bold weight. The renderer
    /// combines this with a cell's BOLD attribute to decide if the COLR
    /// synthesis path should kick in on top of the rasterized glyph.
    pub fn font_is_bold(
        &self,
        font_index: usize,
    ) -> bool {
        if matches!(
            font_index,
            legacy::FONT_INDEX | rasterize::MISSING_FONT_INDEX
        ) {
            return false;
        }
        self.fonts
            .face(font_index)
            .map(|font| font.is_bold)
            .unwrap_or(self.final_font.is_bold)
    }

    /// Whether `font_index`'s face was loaded as an italic/oblique variant.
    /// When false and the cell wants italic, the renderer synthesizes italic
    /// by shearing the glyph quad.
    pub fn font_is_italic(
        &self,
        font_index: usize,
    ) -> bool {
        if matches!(
            font_index,
            legacy::FONT_INDEX | rasterize::MISSING_FONT_INDEX
        ) {
            return false;
        }
        self.fonts
            .face(font_index)
            .map(|font| font.is_italic)
            .unwrap_or(self.final_font.is_italic)
    }

    /// Whether `font_index` is a colour-glyph font (COLR/CBDT/sbix/SVG).
    pub fn font_is_color(
        &self,
        font_index: usize,
    ) -> bool {
        if matches!(
            font_index,
            legacy::FONT_INDEX | rasterize::MISSING_FONT_INDEX
        ) {
            return false;
        }
        self.fonts
            .face(font_index)
            .map(|font| font.is_color())
            .unwrap_or(self.final_font.is_color)
    }

    /// Whether bold text shaped with this face needs synthetic weight.
    pub fn needs_synthetic_bold(
        &self,
        font_index: usize,
    ) -> bool {
        !matches!(
            font_index,
            legacy::FONT_INDEX | drcs::FONT_INDEX | rasterize::MISSING_FONT_INDEX
        ) && !self.font_is_bold(font_index)
    }

    /// Foreground to include in raster cache keys for COLR and SVG color
    /// glyphs.
    pub fn colr_foreground(
        &self,
        font_index: usize,
        rgb: [u8; 3],
    ) -> Option<[u8; 3]> {
        if font_index == drcs::FONT_INDEX || !self.font_is_color(font_index) {
            return None;
        }
        let font = loader::load_font_candidate(font_index, &self.fonts, &self.final_font)?;
        font.as_loaded().foreground_color.then_some(rgb)
    }

    /// Convert a pixel viewport into terminal grid dimensions.
    pub fn grid_dimensions(
        &self,
        pixel_width: u32,
        pixel_height: u32,
    ) -> (u32, u32) {
        let cols = (pixel_width / self.cell_width).max(1);
        let rows = (pixel_height / self.cell_height).max(1);
        (cols, rows)
    }

    /// Baseline offset from the top of a cell, in pixels.
    pub fn baseline_offset(&self) -> f32 {
        self.ascent
    }

    /// Apply a new DPI scale factor, updating cell metrics and the cache
    /// generation even if the rounded cell dimensions stay the same.
    pub fn set_scale_factor(
        &mut self,
        scale: f32,
    ) {
        let effective = self.base_font_size * scale;
        if (effective - self.font_size).abs() < f32::EPSILON {
            return;
        }
        self.font_size = effective;
        self.font_generation = self.font_generation.wrapping_add(1);
        self.recompute_metrics();
    }

    /// Shape an entire terminal row with font fallback and plan caching.
    /// Takes `&[SmolStr]` directly from the terminal's SoA storage, plus
    /// parallel `&[CellAttrs]` so each cell can pick the bold/italic variant
    /// of the primary family.
    pub fn shape_row(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
    ) -> Vec<ShapedGlyph> {
        self.shape_row_with_drcs(cells, attrs, None)
    }

    /// Shape with the session's explicit downloadable-font context.
    pub fn shape_row_with_drcs(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
        drcs: Option<DrcsContext<'_>>,
    ) -> Vec<ShapedGlyph> {
        self.shape_styled_row(cells, attrs, None, drcs)
    }

    /// Shape while keeping glyphs within runs of the same foreground style.
    pub fn shape_styled_row(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
        foregrounds: Option<&[u32]>,
        drcs: Option<DrcsContext<'_>>,
    ) -> Vec<ShapedGlyph> {
        shape::shape_row(self, cells, attrs, foregrounds, drcs, true)
    }

    /// Rasterize a glyph from a specific font in the chain.
    ///
    /// Probes color-glyph tables in scalable-first order (COLR, SVG, sbix,
    /// CBDT), then falls back to `glyf` outlines.
    pub fn rasterize_glyph(
        &self,
        font_index: usize,
        glyph_index: u16,
        cells_wide: u32,
    ) -> RasterizedGlyph {
        self.rasterize_glyph_with_drcs(font_index, glyph_index, cells_wide, None)
    }

    /// Rasterize against the same font snapshot and DRCS context used to shape.
    pub fn rasterize_glyph_with_drcs(
        &self,
        font_index: usize,
        glyph_index: u16,
        cells_wide: u32,
        drcs: Option<DrcsContext<'_>>,
    ) -> RasterizedGlyph {
        self.rasterize_glyph_with_color(font_index, glyph_index, cells_wide, drcs, [0; 3])
    }

    /// Rasterize COLR foreground layers with the resolved cell foreground.
    pub fn rasterize_glyph_with_color(
        &self,
        font_index: usize,
        glyph_index: u16,
        cells_wide: u32,
        drcs: Option<DrcsContext<'_>>,
        foreground: [u8; 3],
    ) -> RasterizedGlyph {
        self.rasterize_styled_glyph(font_index, glyph_index, cells_wide, drcs, foreground, false)
    }

    /// Rasterize a glyph with synthetic bold when shaping could not select a
    /// bold face.
    pub fn rasterize_styled_glyph(
        &self,
        font_index: usize,
        glyph_index: u16,
        cells_wide: u32,
        drcs: Option<DrcsContext<'_>>,
        foreground: [u8; 3],
        synthetic_bold: bool,
    ) -> RasterizedGlyph {
        self.rasterize_styled_glyph_with_x_scale(
            font_index,
            glyph_index,
            cells_wide,
            drcs,
            foreground,
            synthetic_bold,
            1.0,
        )
    }

    pub fn rasterize_styled_glyph_with_x_scale(
        &self,
        font_index: usize,
        glyph_index: u16,
        cells_wide: u32,
        drcs: Option<DrcsContext<'_>>,
        foreground: [u8; 3],
        synthetic_bold: bool,
        x_scale: f32,
    ) -> RasterizedGlyph {
        self.rasterize_styled_glyph_with_scale(
            font_index,
            glyph_index,
            cells_wide,
            drcs,
            foreground,
            synthetic_bold,
            x_scale,
            [1.0, 1.0],
        )
    }

    pub fn rasterize_styled_glyph_with_scale(
        &self,
        font_index: usize,
        glyph_index: u16,
        cells_wide: u32,
        drcs: Option<DrcsContext<'_>>,
        foreground: [u8; 3],
        synthetic_bold: bool,
        x_scale: f32,
        layout_scale: [f32; 2],
    ) -> RasterizedGlyph {
        let mut glyph = rasterize::rasterize_glyph(
            self,
            font_index,
            glyph_index,
            cells_wide,
            drcs,
            foreground,
            synthetic_bold,
            x_scale,
            layout_scale,
        );
        if synthetic_bold && glyph.is_color {
            rasterize::embolden_color_bitmap(&mut glyph);
        }
        glyph
    }
}

#[cfg(test)]
mod tests;

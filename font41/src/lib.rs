#![forbid(unsafe_code)]

//! Font discovery, shaping, fallback, and glyph rasterization for `term41`.
//!
//! The renderer asks this crate to shape terminal rows into positioned glyphs
//! and to rasterize individual glyph ids into RGBA bitmaps suitable for the
//! GPU atlas. Font fallback is ordered by user configuration, with embedded
//! Fairfax HD as the final fallback.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;

use harfrust::ShapePlan;
use smol_str::SmolStr;

use crate::attrs::CellAttrs;

/// Per-cell text attribute flags.
pub mod attrs;
mod bitmap;
mod charmap;
mod color_math;
mod color_raster;
mod color_tables;
mod colr;
mod colr_math;
mod drcs;
mod families;
pub mod glyph;
mod glyph_request;
mod legacy;
mod loader;
mod metrics;
mod outline;
mod rasterize;
mod shape;
mod svg;

/// The embedded Fairfax HD font (ultimate fallback).
static FAIRFAX_HD: &[u8] = include_bytes!("../resources/fonts/FairfaxHD.ttf");

const DEFAULT_FONT_SIZE: f32 = 24.0;

fn valid_font_size(size: f32) -> bool {
    size.is_finite() && size > 0.0
}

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
    pub(crate) fn empty() -> Self {
        Self {
            bitmap: Vec::new(),
            width: 0,
            height: 0,
            bearing_x: 0,
            bearing_y: 0,
            is_color: false,
        }
    }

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
pub use self::drcs::GLYPHS_PER_SET as DRCS_GLYPHS_PER_SET;
pub use self::drcs::GeometryClass as DrcsGeometryClass;
pub use self::drcs::GlyphDef as DrcsGlyphDef;
pub use self::drcs::GlyphMap as DrcsGlyphMap;
pub use self::drcs::cell_text as drcs_cell_text;
pub use self::drcs::encode_cell as encode_drcs_cell;
pub use self::drcs::encode_char as encode_drcs_char;
pub use self::drcs::fills_cell as drcs_fills_cell;
pub use self::glyph_request::GlyphCacheKey;
pub use self::glyph_request::GlyphRasterRequest;
pub use self::legacy::has_diagonal_edges as cell_graphic_has_diagonals;

/// Identifies the source of a glyph within the current font snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontId {
    /// A face in the configured chain, including the Nerd Font fallback.
    Face(u32),
    /// The embedded Fairfax HD face.
    EmbeddedFallback,
    /// A face in the system fallback list.
    System(u32),
    /// A built-in cell graphic, such as a block element or braille.
    CellGraphic,
    /// A DEC downloaded bitmap glyph selected by terminal geometry.
    Drcs,
    /// An APC glyph registration selected by its glossary slot.
    Glossary,
    /// The placeholder for an uncovered cell.
    Missing,
}

/// A shaped glyph with its position info, ready for rendering.
pub struct ShapedGlyph {
    /// Font-specific glyph id.
    pub glyph_id: u16,
    pub font_id: FontId,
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
    snapshot: FontSnapshot,
    shape_cache: ShapeCache,
    font_size: f32,
    cell_width: u32,
    fallback_revision: usize,
}

/// Lightweight resident font-coverage handle without shaping caches or glyph
/// advance measurement.
pub struct FontCoverage {
    snapshot: FontSnapshot,
    font_size: f32,
    cell_width: u32,
    fallback_revision: usize,
}

impl std::fmt::Debug for FontCoverage {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("FontCoverage")
            .field("fallback_revision", &self.fallback_revision)
            .finish_non_exhaustive()
    }
}

impl FontCoverage {
    /// Check resident fonts without starting a font load on the PTY thread.
    pub fn covers(
        &self,
        ch: char,
    ) -> Option<bool> {
        self.snapshot.fonts.covers(&self.snapshot.final_font, ch)
    }

    /// Stable identity for this font snapshot and display configuration.
    pub fn identity(&self) -> [usize; 5] {
        [
            Arc::as_ptr(&self.snapshot.fonts) as usize,
            Arc::as_ptr(&self.snapshot.final_font) as usize,
            self.fallback_revision,
            self.font_size.to_bits() as usize,
            self.cell_width as usize,
        ]
    }

    /// Whether this coverage handle still matches the given rendering context.
    pub fn matches(
        &self,
        fonts: &FontSystem,
    ) -> bool {
        Arc::ptr_eq(&self.snapshot.fonts, &fonts.snapshot.fonts)
            && Arc::ptr_eq(&self.snapshot.final_font, &fonts.snapshot.final_font)
            && self.fallback_revision == fonts.discovery.fallback_revision
            && self.font_size == fonts.display.font_size
            && self.cell_width == fonts.display.cell_width
    }
}

impl std::fmt::Debug for GraphemeWidths {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("GraphemeWidths")
            .field("cell_width", &self.cell_width)
            .finish_non_exhaustive()
    }
}

impl GraphemeWidths {
    /// Check resident fonts without starting a font load on the PTY thread.
    pub fn covers(
        &self,
        ch: char,
    ) -> Option<bool> {
        self.snapshot.fonts.covers(&self.snapshot.final_font, ch)
    }

    /// Whether this resolver can still be used with the given rendering
    /// context.
    pub fn matches(
        &self,
        fonts: &FontSystem,
    ) -> bool {
        self.same_grid_fonts(fonts) && self.fallback_revision == fonts.discovery.fallback_revision
    }

    fn same_grid_fonts(
        &self,
        fonts: &FontSystem,
    ) -> bool {
        Arc::ptr_eq(&self.snapshot.fonts, &fonts.snapshot.fonts)
            && Arc::ptr_eq(&self.snapshot.final_font, &fonts.snapshot.final_font)
            && self.font_size == fonts.display.font_size
            && self.cell_width == fonts.display.cell_width
    }

    /// Follow the renderer's frame boundary without discarding settled widths.
    pub fn refresh(
        &mut self,
        fonts: &FontSystem,
    ) {
        // A tab can move to a window that has not installed the same results
        // yet.
        if self.same_grid_fonts(fonts)
            && self.fallback_revision <= fonts.discovery.fallback_revision
        {
            self.fallback_revision = fonts.discovery.fallback_revision;
        } else {
            *self = fonts.grapheme_widths();
        }
    }

    /// Resolve the shaped advance to the nearest one- or two-cell span.
    /// Missing glyphs and unusually long clusters use one cell.
    pub fn columns(
        &mut self,
        text: &str,
        attrs: CellAttrs,
    ) -> usize {
        let mut fallback_misses = 0;
        measure_ambiguous_columns(
            &self.snapshot,
            &mut self.shape_cache,
            self.font_size,
            self.cell_width,
            self.fallback_revision,
            &mut fallback_misses,
            text,
            attrs,
        )
    }
}

struct CachedWidth {
    columns: usize,
    fallback: FallbackDependency,
}

/// A cached text result may need another shaping pass after a fallback miss.
/// Only compare within one context and raster generation.
#[derive(Clone, Copy)]
pub struct FallbackDependency(Option<usize>);

impl FallbackDependency {
    pub fn is_current(
        self,
        fonts: &FontSystem,
    ) -> bool {
        self.matches_revision(fonts.discovery.fallback_revision)
    }

    fn matches_revision(
        self,
        revision: usize,
    ) -> bool {
        self.0.is_none_or(|previous| previous == revision)
    }
}

/// Font system: manages an ordered list of fonts with fallback and plan
/// caching. Families are kept in user-declared order; the first entry is the
/// primary text face, and later entries provide fallback glyphs for cells the
/// primary cannot cover. Each family carries up to four weight/style variants;
/// missing variants degrade to `regular` with synthesis at render time.
pub struct FontSystem {
    snapshot: FontSnapshot,
    display: DisplayMetrics,
    shape_cache: ShapeCache,
    discovery: DiscoveryState,
}

#[derive(Clone)]
struct FontSnapshot {
    final_font: Arc<loader::LoadedFont>,
    fonts: Arc<loader::FontSet>,
}

#[derive(Default)]
struct DiscoveryState {
    pending_fonts: Option<loader::PendingFonts>,
    fallback_revision: usize,
    fallback_misses: u64,
    fallback_waiter: arc_swap::ArcSwapOption<std::thread::Thread>,
    #[cfg(feature = "system-fonts")]
    fonts_config: Option<String>,
}

#[derive(Default)]
struct ShapeCache {
    plan_cache: HashMap<shape::PlanKey, ShapePlan>,
    row_scratch: shape::RowScratch,
    uniform_attrs: Vec<CellAttrs>,
    missing_system_coverage: shape::MissingSystemCoverage,
    width_cache: HashMap<(SmolStr, CellAttrs, u32), CachedWidth>,
}

#[derive(Clone, Copy)]
struct DisplayMetrics {
    font_generation: u64,
    /// Current terminal cell width in physical pixels.
    cell_width: u32,
    /// Current terminal cell height in physical pixels.
    cell_height: u32,
    /// Supersampling factor per axis for outline, COLR, and SVG glyphs.
    supersample: u32,
    /// Effective font size after DPI scaling.
    font_size: f32,
    ascent: f32,
    /// The user-configured font size before DPI scaling.
    base_font_size: f32,
    scale_factor: f32,
}

impl DisplayMetrics {
    fn shaping_metrics(self) -> shape::ShapingMetrics {
        shape::ShapingMetrics {
            font_size: self.font_size,
            cell_width: self.cell_width,
            vertical: Some((self.cell_height, self.ascent)),
        }
    }
}

fn measure_ambiguous_columns(
    snapshot: &FontSnapshot,
    cache: &mut ShapeCache,
    font_size: f32,
    cell_width: u32,
    fallback_revision: usize,
    fallback_misses: &mut u64,
    text: &str,
    attrs: CellAttrs,
) -> usize {
    const MAX_CACHED_WIDTHS: usize = 1024;
    const MAX_MEASURED_BYTES: usize = 64;
    if text.len() > MAX_MEASURED_BYTES {
        return 1;
    }
    let style = attrs & (CellAttrs::BOLD | CellAttrs::ITALIC);
    let key = (SmolStr::new(text), style, font_size.to_bits());
    if let Some(width) = cache.width_cache.get(&key) {
        if width.fallback.matches_revision(fallback_revision) {
            return width.columns;
        }
    } else if cache.width_cache.len() == MAX_CACHED_WIDTHS {
        cache.width_cache.clear();
    }
    let misses = *fallback_misses;
    let cells = [key.0.clone(), SmolStr::default()];
    let advance: f32 = shape::shape_row(
        snapshot,
        cache,
        shape::ShapingMetrics {
            font_size,
            cell_width,
            vertical: None,
        },
        fallback_revision,
        fallback_misses,
        &cells,
        &[style; 2],
        None,
        None,
    )
    .iter()
    .map(|glyph| glyph.x_advance)
    .sum();
    let columns = if advance >= cell_width as f32 * 1.5 {
        2
    } else {
        1
    };
    let fallback = FallbackDependency((misses != *fallback_misses).then_some(fallback_revision));
    cache
        .width_cache
        .insert(key, CachedWidth { columns, fallback });
    columns
}

/// Identifies compatible glyph rasters across independent font systems.
/// Font IDs are stable within one published set, even as fallback loads.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct RasterContext {
    fonts: loader::FontSetId,
    cell: [u32; 2],
    size: u32,
    ascent: u32,
    supersample: u32,
}

fn initial_font_set() -> &'static Arc<loader::FontSet> {
    // New windows can share rasters before discovery publishes the first set.
    static INITIAL: LazyLock<Arc<loader::FontSet>> = LazyLock::new(Arc::default);
    &INITIAL
}

fn embedded_font() -> &'static Arc<loader::LoadedFont> {
    static EMBEDDED: LazyLock<Arc<loader::LoadedFont>> = LazyLock::new(|| {
        Arc::new(
            loader::load_font(Arc::new(FAIRFAX_HD), 0, false, false)
                .expect("Failed to load embedded font"),
        )
    });
    &EMBEDDED
}

impl FontSystem {
    /// Combine with `GlyphCacheKey` and the applicable downloaded glyph
    /// definitions.
    pub fn raster_context(&self) -> RasterContext {
        RasterContext {
            fonts: self.snapshot.fonts.id,
            cell: [self.display.cell_width, self.display.cell_height],
            size: self.display.font_size.to_bits(),
            ascent: self.display.ascent.to_bits(),
            supersample: self.display.supersample,
        }
    }

    /// Measure an ambiguous grapheme before fitting the glyph to the grid.
    /// Cache up to 1024 measurements per context, clearing the cache when full.
    /// Clusters longer than 64 bytes use one cell without shaping.
    pub fn ambiguous_columns(
        &mut self,
        text: &str,
        attrs: CellAttrs,
    ) -> usize {
        measure_ambiguous_columns(
            &self.snapshot,
            &mut self.shape_cache,
            self.display.font_size,
            self.display.cell_width,
            self.discovery.fallback_revision,
            &mut self.discovery.fallback_misses,
            text,
            attrs,
        )
    }

    /// Create a font system, reusing a cached font set when available and
    /// otherwise starting asynchronous system-font loading.
    ///
    /// Until a font set is installed, shaping uses the embedded Fairfax HD
    /// fallback. Invalid sizes use 24 pixels; supersampling is clamped to
    /// 1..=8.
    #[cfg(feature = "system-fonts")]
    pub fn new(
        fonts_config: Option<String>,
        font_size: f32,
        supersample: u32,
    ) -> Self {
        let (initial_fonts, pending_fonts) = match loader::start_font_load(fonts_config.clone()) {
            loader::FontLoadStart::Ready(fonts) => (Some(fonts), None),
            loader::FontLoadStart::Pending { initial, pending } => (initial, Some(pending)),
        };
        Self::with_fonts(
            fonts_config,
            font_size,
            supersample,
            initial_fonts,
            pending_fonts,
        )
    }

    /// Start with Fairfax HD alone. No discovery or worker is started.
    /// Invalid sizes use 24 pixels; supersampling is clamped to 1..=8.
    pub fn embedded(
        font_size: f32,
        supersample: u32,
    ) -> Self {
        Self::with_fonts(
            #[cfg(feature = "system-fonts")]
            None,
            font_size,
            supersample,
            None,
            None,
        )
    }

    fn with_fonts(
        #[cfg(feature = "system-fonts")] fonts_config: Option<String>,
        font_size: f32,
        supersample: u32,
        initial_fonts: Option<Arc<loader::FontSet>>,
        pending_fonts: Option<loader::PendingFonts>,
    ) -> Self {
        let font_size = if valid_font_size(font_size) {
            font_size
        } else {
            log::warn!("Invalid font size {font_size}; using {DEFAULT_FONT_SIZE}");
            DEFAULT_FONT_SIZE
        };
        let fonts = initial_fonts.unwrap_or_else(|| initial_font_set().clone());
        let fallback_revision = fonts.system.revision();
        let mut font_system = Self {
            snapshot: FontSnapshot {
                final_font: embedded_font().clone(),
                fonts,
            },
            discovery: DiscoveryState {
                pending_fonts,
                fallback_revision,
                #[cfg(feature = "system-fonts")]
                fonts_config,
                ..Default::default()
            },
            shape_cache: ShapeCache::default(),
            display: DisplayMetrics {
                font_generation: 0,
                cell_width: 1,
                cell_height: 1,
                font_size,
                ascent: 0.0,
                base_font_size: font_size,
                scale_factor: 1.0,
                supersample: rasterize::normalize_supersample(supersample),
            },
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
            snapshot: self.snapshot.clone(),
            display: self.display,
            shape_cache: ShapeCache::default(),
            discovery: DiscoveryState {
                pending_fonts: self.discovery.pending_fonts.clone(),
                fallback_revision: self.discovery.fallback_revision,
                #[cfg(feature = "system-fonts")]
                fonts_config: self.discovery.fonts_config.clone(),
                ..Default::default()
            },
        }
    }

    /// Create a grid width resolver for the installed fonts and current DPI.
    pub fn grapheme_widths(&self) -> GraphemeWidths {
        GraphemeWidths {
            snapshot: self.snapshot.clone(),
            shape_cache: ShapeCache::default(),
            font_size: self.display.font_size,
            cell_width: self.display.cell_width,
            fallback_revision: self.discovery.fallback_revision,
        }
    }

    /// Create a lightweight resident font-coverage handle without shaping
    /// caches or advance measurement.
    pub fn glyph_coverage(&self) -> FontCoverage {
        FontCoverage {
            snapshot: self.snapshot.clone(),
            font_size: self.display.font_size,
            cell_width: self.display.cell_width,
            fallback_revision: self.discovery.fallback_revision,
        }
    }

    /// Horizontal bounds of the positioned outline ink, rounded out to raster
    /// pixels.
    pub fn outline_x_bounds(
        &self,
        glyph: &ShapedGlyph,
    ) -> Option<(f32, f32)> {
        let candidate = match glyph.font_id {
            FontId::Face(_) | FontId::EmbeddedFallback | FontId::System(_) => {
                loader::load_font_candidate(
                    glyph.font_id,
                    &self.snapshot.fonts,
                    &self.snapshot.final_font,
                )?
            }
            FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => return None,
        };
        let loaded = candidate.as_loaded();
        if loaded.is_color {
            return None;
        }
        let font = loader::loaded_font_ref(loaded).ok()?;
        let scale = self.display.font_size / loaded.units_per_em;
        let (left, right) = rasterize::outline_raster_x_bounds(
            &font,
            glyph.glyph_id,
            scale,
            glyph.x_scale,
            self.display.supersample,
        )?;
        Some((left + glyph.x_offset, right + glyph.x_offset))
    }

    /// Apply size and supersampling changes immediately and load any new font
    /// list on a background worker. Ignore the reload if the size or its
    /// DPI-scaled value is zero, negative, or nonfinite. Clamp supersampling
    /// to 1..=8.
    #[cfg(feature = "system-fonts")]
    pub fn reload(
        &mut self,
        fonts_config: Option<String>,
        font_size: f32,
        supersample: u32,
    ) {
        let effective = font_size * self.display.scale_factor;
        if !valid_font_size(font_size) || !valid_font_size(effective) {
            log::warn!(
                "Invalid font size {font_size} at DPI scale {}",
                self.display.scale_factor
            );
            return;
        }
        if self.discovery.fonts_config != fonts_config {
            self.discovery.pending_fonts = Some(loader::start_font_rescan(fonts_config.clone()));
            self.discovery.fonts_config = fonts_config;
            self.wake_when_fonts_ready(std::thread::current());
        }
        self.display.base_font_size = font_size;
        self.display.font_size = effective;
        self.display.supersample = rasterize::normalize_supersample(supersample);
        self.shape_cache.plan_cache.clear();
        self.display.font_generation = self.display.font_generation.wrapping_add(1);
        self.recompute_metrics();
    }

    /// Wake the rendering thread for discovery and subsequent fallback results.
    /// Each fork registers its own rendering thread.
    pub fn wake_when_fonts_ready(
        &self,
        thread: std::thread::Thread,
    ) {
        if let Some(pending) = &self.discovery.pending_fonts {
            pending.wake_when_ready(thread.clone());
        }
        let waiter = Arc::new(thread);
        self.snapshot
            .fonts
            .system
            .watch(&waiter, self.discovery.fallback_revision);
        self.discovery.fallback_waiter.store(Some(waiter));
    }

    /// Cache generation for glyph rasters. Publishing additional fallback
    /// faces preserves every existing font ID and raster.
    /// Compare generations only within one instance, including after a fork.
    pub fn font_generation(&self) -> u64 {
        self.display.font_generation
    }

    /// Capture before shaping a batch of text, then pass to `fallback_since`.
    pub fn fallback_misses(&self) -> u64 {
        self.discovery.fallback_misses
    }

    /// Track provisional output, including emoji temporarily shaped as text.
    pub fn fallback_since(
        &self,
        misses: u64,
    ) -> FallbackDependency {
        FallbackDependency(
            (misses != self.discovery.fallback_misses).then_some(self.discovery.fallback_revision),
        )
    }

    /// Whether the final result of system font discovery still needs to be
    /// installed in this context. A cached set can be in use while this is
    /// true.
    pub fn font_discovery_pending(&self) -> bool {
        self.discovery.pending_fonts.is_some()
    }

    /// Whether this context has installed a font set from the loader. A cached
    /// set is enough to begin laying out the window during a background scan.
    pub fn has_loaded_fonts(&self) -> bool {
        self.discovery.pending_fonts.is_none()
            || !Arc::ptr_eq(&self.snapshot.fonts, initial_font_set())
    }

    /// Install discovered fonts and fallback results at a frame boundary.
    /// A fallback miss can take multiple frames: the worker publishes coverage
    /// first, then loads matching faces on demand. On true, retry provisional
    /// text. Only discard rasters when `font_generation()` also changes.
    pub fn sync_loaded_fonts(&mut self) -> bool {
        let replaced = self.install_pending_fonts();
        let revision = self.snapshot.fonts.system.revision();
        if !replaced && revision == self.discovery.fallback_revision {
            return false;
        }
        self.discovery.fallback_revision = revision;
        if replaced {
            if let Some(waiter) = self.discovery.fallback_waiter.load().as_ref() {
                self.snapshot.fonts.system.watch(waiter, revision);
            }
            self.recompute_metrics();
            self.shape_cache.plan_cache.clear();
            self.display.font_generation = self.display.font_generation.wrapping_add(1);
        }
        true
    }

    fn install_pending_fonts(&mut self) -> bool {
        let Some(pending) = &self.discovery.pending_fonts else {
            return false;
        };
        let Some(fonts) = pending.fonts.get().cloned() else {
            return false;
        };
        self.discovery.pending_fonts = None;
        if Arc::ptr_eq(&self.snapshot.fonts, &fonts) {
            return false;
        }
        self.snapshot.fonts = fonts;
        true
    }

    /// Recompute cell_width, cell_height, and ascent from the largest loaded
    /// font metrics and the current effective font_size. Shared by `new()`,
    /// `reload()`, `sync_loaded_fonts()`, and `set_scale_factor()`.
    fn recompute_metrics(&mut self) {
        // A replacement face can change advances even at identical grid
        // metrics.
        self.shape_cache.width_cache.clear();
        let metrics = metrics::font_system_metrics(
            &self.snapshot.fonts.faces,
            &self.snapshot.final_font,
            self.display.font_size,
        );
        (
            self.display.cell_width,
            self.display.cell_height,
            self.display.ascent,
        ) = (metrics.cell_width, metrics.cell_height, metrics.ascent);
    }

    /// Terminal cell width in physical pixels.
    pub fn cell_width(&self) -> u32 {
        self.display.cell_width
    }

    /// Terminal cell height in physical pixels.
    pub fn cell_height(&self) -> u32 {
        self.display.cell_height
    }

    /// Override the cell dimensions until the font metrics are recomputed.
    /// Reject zero dimensions without changing either dimension or the caches.
    pub fn set_cell_dimensions(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(), &'static str> {
        if width == 0 || height == 0 {
            return Err("terminal cell dimensions must be positive");
        }
        if (width, height) != (self.display.cell_width, self.display.cell_height) {
            (self.display.cell_width, self.display.cell_height) = (width, height);
            self.shape_cache.width_cache.clear();
            self.display.font_generation = self.display.font_generation.wrapping_add(1);
        }
        Ok(())
    }

    /// Whether the face was loaded as a bold weight. The renderer
    /// combines this with a cell's BOLD attribute to decide if the COLR
    /// synthesis path should kick in on top of the rasterized glyph.
    pub fn font_is_bold(
        &self,
        font_id: FontId,
    ) -> bool {
        match font_id {
            FontId::Face(_) | FontId::System(_) => self
                .snapshot
                .fonts
                .face(font_id)
                .is_some_and(|font| font.is_bold),
            FontId::EmbeddedFallback => self.snapshot.final_font.is_bold,
            FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => false,
        }
    }

    /// Whether the face was loaded as an italic/oblique variant.
    /// When false and the cell wants italic, the renderer synthesizes italic
    /// by shearing the glyph quad.
    pub fn font_is_italic(
        &self,
        font_id: FontId,
    ) -> bool {
        match font_id {
            FontId::Face(_) | FontId::System(_) => self
                .snapshot
                .fonts
                .face(font_id)
                .is_some_and(|font| font.is_italic),
            FontId::EmbeddedFallback => self.snapshot.final_font.is_italic,
            FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => false,
        }
    }

    /// Whether the face carries OpenType color glyphs (COLR/CBDT/sbix/SVG).
    pub fn font_is_color(
        &self,
        font_id: FontId,
    ) -> bool {
        match font_id {
            FontId::Face(_) | FontId::System(_) => self
                .snapshot
                .fonts
                .face(font_id)
                .is_some_and(loader::LazyFontFace::is_color),
            FontId::EmbeddedFallback => self.snapshot.final_font.is_color,
            FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => false,
        }
    }

    /// Whether bold text shaped with this face needs synthetic weight.
    pub fn needs_synthetic_bold(
        &self,
        font_id: FontId,
    ) -> bool {
        match font_id {
            FontId::Face(_) | FontId::EmbeddedFallback | FontId::System(_) => {
                !self.font_is_bold(font_id)
            }
            FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => false,
        }
    }

    /// Foreground to include in raster cache keys for COLR and SVG color
    /// glyphs.
    pub fn colr_foreground(
        &self,
        font_id: FontId,
        rgb: [u8; 3],
    ) -> Option<[u8; 3]> {
        let font = match font_id {
            FontId::Face(_) | FontId::EmbeddedFallback | FontId::System(_) => {
                if !self.font_is_color(font_id) {
                    return None;
                }
                loader::load_font_candidate(
                    font_id,
                    &self.snapshot.fonts,
                    &self.snapshot.final_font,
                )?
            }
            FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => return None,
        };
        font.as_loaded().foreground_color.then_some(rgb)
    }

    /// Convert a pixel viewport into terminal grid dimensions.
    pub fn grid_dimensions(
        &self,
        pixel_width: u32,
        pixel_height: u32,
    ) -> (u32, u32) {
        let cols = (pixel_width / self.display.cell_width).max(1);
        let rows = (pixel_height / self.display.cell_height).max(1);
        (cols, rows)
    }

    /// Baseline offset from the top of a cell, in pixels.
    pub fn baseline_offset(&self) -> f32 {
        self.display.ascent
    }

    /// Apply a new DPI scale factor, updating cell metrics and the cache
    /// generation even if the rounded cell dimensions stay the same.
    /// Ignore factors that produce a zero, negative, or nonfinite size.
    pub fn set_scale_factor(
        &mut self,
        scale: f32,
    ) {
        let effective = self.display.base_font_size * scale;
        if !valid_font_size(effective) {
            log::warn!(
                "Invalid DPI scale {scale} for font size {}",
                self.display.base_font_size
            );
            return;
        }
        self.display.scale_factor = scale;
        if effective == self.display.font_size {
            return;
        }
        self.display.font_size = effective;
        self.display.font_generation = self.display.font_generation.wrapping_add(1);
        self.recompute_metrics();
    }

    /// Shape an entire terminal row with font fallback and plan caching.
    /// Takes `&[SmolStr]` directly from the terminal's SoA storage, plus
    /// parallel `&[CellAttrs]` so each cell can pick the bold/italic variant
    /// of the primary family.
    /// Returns no glyphs and logs a warning for invalid row inputs.
    /// See [`Self::shape_styled_row`] for the input requirements.
    pub fn shape_row(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
    ) -> Vec<ShapedGlyph> {
        self.shape_row_with_drcs(cells, attrs, None)
    }

    /// Shape a row whose cells all use the default style.
    pub fn shape_plain_row(
        &mut self,
        cells: &[SmolStr],
    ) -> Vec<ShapedGlyph> {
        self.shape_uniform_row(cells, CellAttrs::default())
    }

    /// Shape a row with the same style in every cell.
    pub fn shape_uniform_row(
        &mut self,
        cells: &[SmolStr],
        attrs: CellAttrs,
    ) -> Vec<ShapedGlyph> {
        let mut scratch = std::mem::take(&mut self.shape_cache.uniform_attrs);
        scratch.clear();
        scratch.resize(cells.len(), attrs);
        let glyphs = self.shape_row(cells, &scratch);
        self.shape_cache.uniform_attrs = scratch;
        glyphs
    }

    /// Shape with the session's explicit downloadable-font context.
    /// See [`Self::shape_styled_row`] for the input requirements.
    pub fn shape_row_with_drcs(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
        drcs: Option<DrcsContext<'_>>,
    ) -> Vec<ShapedGlyph> {
        self.shape_styled_row(cells, attrs, None, drcs)
    }

    /// Shape while keeping glyphs within runs of the same foreground style.
    ///
    /// `attrs` and `foregrounds`, when provided, must have one entry per cell.
    /// A row may contain at most 65,536 cells, since glyph columns are `u16`
    /// indices starting at zero. Invalid input logs a warning and returns no
    /// glyphs.
    pub fn shape_styled_row(
        &mut self,
        cells: &[SmolStr],
        attrs: &[CellAttrs],
        foregrounds: Option<&[u32]>,
        drcs: Option<DrcsContext<'_>>,
    ) -> Vec<ShapedGlyph> {
        shape::shape_row(
            &self.snapshot,
            &mut self.shape_cache,
            self.display.shaping_metrics(),
            self.discovery.fallback_revision,
            &mut self.discovery.fallback_misses,
            cells,
            attrs,
            foregrounds,
            drcs,
        )
    }
}

#[cfg(feature = "system-fonts")]
#[cfg(test)]
mod tests;

mod glyph_cache;
mod images;
mod overlays;
mod raster;
mod rows;
mod shaped_rows;
mod tab_bar;
pub use drag_preview::DragPreviewImage;
pub use drag_preview::DragPreviewImages;
pub use drag_preview::drag_preview;
mod drag_preview;

#[cfg(feature = "window")]
use std::num::NonZeroU32;
#[cfg(feature = "window")]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use config41::ColorPalette;
use font41::FontSystem;
use font41::GlyphRasterRequest;
use font41::attrs::CellAttrs;
use glyph_cache::GlyphCache;
#[cfg(feature = "window")]
use image41::background::BackgroundFrame;
#[cfg(feature = "window")]
use image41::background::BackgroundPlayback;
use images::ImageCache;
#[cfg(feature = "window")]
use images::paint_scaled_wallpaper;
#[cfg(test)]
use images::paint_visible_images;
use palette::Srgb;
use raster::blit_glyph_region;
use raster::fill_rect;
use raster::fill_rect_rgba;
use raster::pack_rgb;
use raster::pixel_span;
use raster::rect_i32;
#[cfg(feature = "window")]
use renderer41::DialogPresentation;
use renderer41::GutterPopup;
use renderer41::GutterPopupLayout;
use renderer41::Overlays;
use renderer41::ResolvedOverlays;
use renderer41::TAB_SPARK_INTERVAL;
#[cfg(any(feature = "window", test))]
use renderer41::TabBarEntry;
#[cfg(feature = "window")]
use renderer41::TabBarHover;
#[cfg(any(feature = "window", test))]
use renderer41::TabContextMenu;
use renderer41::TabId;
use renderer41::TabMenuLayout;
use renderer41::card::CardPaint;
use renderer41::card::CardStyle;
use renderer41::card::card_item_paint;
use renderer41::card::card_paint;
use renderer41::compute_gutter_width;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::blink_phase_off;
use renderer41::frame_state::cursor_blink_phase;
use renderer41::frame_state::cursor_blink_phase_off;
use renderer41::frame_state::duration_until_next_phase;
use renderer41::frame_state::next_text_blink_deadline;
use renderer41::frame_state::terminal_cursor;
use renderer41::frame_state::terminal_cursor_blinks;
use renderer41::layout::FrameLayout;
use renderer41::layout::order_image_layers;
use renderer41::layout::row_hidden_by_sticky_prompt;
use renderer41::layout::snapshot_row_y;
use renderer41::layout::terminal_block_y_offset_rows;
use renderer41::layout::window_grid_dimensions;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::command_completion;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::gutter_marker_rect;
use renderer41::paint::gutter_marker_rgb;
use renderer41::paint::row_blink_attrs;
use renderer41::paint::status_line_chrome_color;
use renderer41::paint::status_line_marker_glyph;
use renderer41::paint::status_line_marker_rect;
use renderer41::row_cache::RowChanges;
use renderer41::row_cache::SnapshotRows;
use rows::RowPaint;
use shaped_rows::ShapedRows;
#[cfg(any(feature = "window", test))]
use smol_str::SmolStr;
#[cfg(feature = "window")]
use softbuffer::Context;
#[cfg(feature = "window")]
use softbuffer::Surface;
use tab_bar::paint_tab_bar;
use tab_bar::paint_tab_tooltip;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;
#[cfg(feature = "window")]
use winit::window::Window;

#[cfg(feature = "window")]
struct CachedBackground {
    path: PathBuf,
    playback: BackgroundPlayback,
    // Keep one frame for repainting at a new size or over a new backing.
    // This owned frame can outlive its slot in the shared decoder.
    frame: Option<Arc<BackgroundFrame>>,
    dim: f32,
    startup: bool,
    scaled: ScaledWallpaper,
}

// One composited surface per software presenter. A 3840x2160 surface fits.
#[cfg(feature = "window")]
const MAX_SCALED_WALLPAPER_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
#[cfg(feature = "window")]
struct WallpaperKey {
    sequence: u64,
    width: usize,
    height: usize,
    dim: f32,
    backing: u32,
}

#[derive(Default)]
#[cfg(feature = "window")]
struct ScaledWallpaper {
    key: Option<WallpaperKey>,
    pixels: Box<[u32]>,
}

#[cfg(feature = "window")]
impl ScaledWallpaper {
    fn store(
        &mut self,
        key: WallpaperKey,
        pixels: &[u32],
    ) {
        if size_of_val(pixels) > MAX_SCALED_WALLPAPER_BYTES {
            *self = Self::default();
            return;
        }
        if self.pixels.len() != pixels.len() {
            // Release the old surface before allocating at the new size.
            self.pixels = Box::default();
            self.pixels = pixels.into();
        } else {
            self.pixels.copy_from_slice(pixels);
        }
        self.key = Some(key);
    }
}

#[cfg(feature = "window")]
fn paint_live_wallpaper(
    scaled: &mut ScaledWallpaper,
    buffer: &mut [u32],
    frame: &BackgroundFrame,
    key: WallpaperKey,
) -> bool {
    if scaled.key == Some(key) {
        buffer.copy_from_slice(&scaled.pixels);
        return true;
    }

    buffer.fill(key.backing);
    let painted = paint_scaled_wallpaper(buffer, key.width, key.height, frame, key.dim);
    if painted {
        scaled.store(key, buffer);
    } else {
        *scaled = ScaledWallpaper::default();
    }
    painted
}

#[cfg(feature = "window")]
impl CachedBackground {
    fn set_dim(
        &mut self,
        dim: f32,
    ) {
        self.dim = dim;
        self.startup = false;
        self.playback.set_active(dim != 0.0);
        if dim == 0.0 {
            self.scaled = ScaledWallpaper::default();
        }
    }

    fn paint(
        &mut self,
        buffer: &mut [u32],
        width: usize,
        height: usize,
        backing: u32,
    ) -> (bool, Option<Instant>) {
        if self.dim == 0.0 {
            buffer.fill(backing);
            return (false, None);
        }
        if self.startup {
            buffer.fill(backing);
            // The window thread must not wait on decoder state or request
            // animation redraws while the compositor is configuring the window.
            if self.frame.is_none() {
                self.frame = self.playback.snapshot();
            }
            let painted = self.frame.as_ref().is_some_and(|frame| {
                images::paint_startup_preview(buffer, width, height, frame, self.dim)
            });
            return (painted, None);
        }
        if let Some(frame) = self.playback.advance() {
            self.frame = Some(frame);
        } else if self.playback.last_sequence() == 0 && !self.playback.is_usable() {
            self.frame = None;
            self.scaled = ScaledWallpaper::default();
            buffer.fill(backing);
            return (false, None);
        }
        let has_wallpaper = if let Some(frame) = &self.frame {
            // The cache is scoped to one playback. Its sequence identifies the
            // held frame without keeping another decoder slot pinned.
            paint_live_wallpaper(
                &mut self.scaled,
                buffer,
                frame,
                WallpaperKey {
                    sequence: self.playback.last_sequence(),
                    width,
                    height,
                    dim: self.dim,
                    backing,
                },
            )
        } else {
            buffer.fill(backing);
            false
        };
        let sampled_at = Instant::now();
        let deadline = self
            .playback
            .next_frame_in()
            .map(|delay| sampled_at + delay);
        (has_wallpaper, deadline)
    }
}

fn paint_background(
    background: Option<&mut CachedBackground>,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    backing: u32,
) -> (bool, Option<Instant>) {
    #[cfg(feature = "window")]
    if let Some(background) = background {
        return background.paint(buffer, width, height, backing);
    }
    #[cfg(not(feature = "window"))]
    let _ = (background, width, height);
    buffer.fill(backing);
    (false, None)
}

#[cfg(not(feature = "window"))]
enum CachedBackground {}
/// Persistent shaping, glyph and image caches for a single terminal.
pub struct Painter {
    font_system: FontSystem,
    app_started: Instant,
    glyph_cache: GlyphCache,
    drcs_glyphs: Option<font41::DrcsGlyphMap>,
    gutter_enabled: bool,
    background: Option<CachedBackground>,
    bell_started: Option<Instant>,
    terminal: TerminalFrameCache,
}
#[derive(Debug)]
pub struct FrameResult {
    pub next_redraw: Option<Instant>,
    pub ime_anchor: Option<renderer41::overlay::ImeAnchor>,
}
impl Painter {
    pub fn terminal(
        font_system: FontSystem,
        app_started: Instant,
    ) -> Self {
        Self::new(font_system, app_started, false)
    }

    fn new(
        font_system: FontSystem,
        app_started: Instant,
        gutter_enabled: bool,
    ) -> Self {
        Self {
            font_system,
            app_started,
            glyph_cache: GlyphCache::new(),
            drcs_glyphs: None,
            gutter_enabled,
            background: None,
            bell_started: None,
            terminal: TerminalFrameCache::default(),
        }
    }

    pub fn fonts(&self) -> &FontSystem {
        &self.font_system
    }

    pub fn replace_fonts(
        &mut self,
        fonts: FontSystem,
    ) {
        self.font_system = fonts;
        self.glyph_cache.clear();
        self.invalidate();
    }

    /// Call after a failed presentation or a change of terminal identity.
    pub fn invalidate(&mut self) {
        self.terminal = TerminalFrameCache::default();
    }

    pub fn bell(
        &mut self,
        now: Instant,
    ) {
        self.bell_started = Some(now)
    }

    /// Rewrite the caller's entire row-major 0x00RRGGBB frame (stride = width).
    /// No pixels are retained. A fresh buffer may be supplied on every call.
    pub fn paint(
        &mut self,
        pixels: &mut [u32],
        width: u32,
        height: u32,
        snap: TermSnapshot,
        images: Vec<VisibleImage>,
        now: Instant,
    ) -> Result<FrameResult, &'static str> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .ok_or("frame too large")?;
        if len == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 || len > pixels.len() {
            return Err("invalid frame dimensions or short buffer");
        }
        let frame = self.draw(
            &mut pixels[..len],
            winit::dpi::PhysicalSize::new(width, height),
            TerminalFrame {
                tab_id: TabId(0),
                snapshot: &snap,
                images: &images,
                mode: TerminalFrameMode::Live,
                blink_sampled_at: now,
                selection: None,
            },
            &Overlays::default().resolve(),
            StartupChrome {
                sampled_at: Some(now),
                ..StartupChrome::default()
            },
        );
        Ok(FrameResult {
            next_redraw: frame.next_redraw,
            ime_anchor: frame.ime_anchor,
        })
    }

    fn draw(
        &mut self,
        buffer: &mut [u32],
        size: winit::dpi::PhysicalSize<u32>,
        terminal: TerminalFrame<'_>,
        overlays: &ResolvedOverlays<'_>,
        chrome: StartupChrome<'_>,
    ) -> PaintedFrame {
        let frame = self.terminal.prepare_frame(&terminal, self.app_started);
        let rows = self.terminal.rows.rows();
        let terminal_deadline = (!terminal.mode.is_frozen())
            .then(|| {
                next_startup_redraw_deadline(
                    &frame,
                    rows,
                    &mut self.terminal.row_blinks,
                    self.app_started,
                    terminal.blink_sampled_at,
                )
            })
            .flatten();
        let snap = frame.snap;
        if !self.drcs_glyphs.as_ref().is_some_and(|glyphs| {
            Arc::ptr_eq(glyphs, &snap.drcs_glyphs)
                || (glyphs.is_empty() && snap.drcs_glyphs.is_empty())
        }) {
            self.glyph_cache.clear_downloaded();
            self.terminal.paint.shaped.clear();
            self.drcs_glyphs = Some(snap.drcs_glyphs.clone());
        }
        let mut painted = paint_frame(
            buffer,
            size,
            &mut self.font_system,
            &mut self.glyph_cache,
            &mut self.terminal.paint,
            rows,
            frame,
            terminal.mode,
            self.app_started,
            self.gutter_enabled,
            self.background.as_mut(),
            self.bell_started,
            overlays,
            chrome,
        );
        painted.next_redraw = terminal_deadline
            .into_iter()
            .chain(painted.next_redraw)
            .min();
        painted
    }
}
struct StartupFrame<'a> {
    snap: &'a TermSnapshot,
    visible_images: &'a [VisibleImage],
    block_y_offset_rows: u32,
    cursor_blink_off: bool,
    blink_off: bool,
    rapid_blink_off: bool,
}

#[derive(Default)]
struct TerminalFrameCache {
    frozen: bool,
    rows: SnapshotRows,
    row_blinks: Vec<Option<CellAttrs>>,
    paint: TerminalPaintCache,
}

#[derive(Default)]
struct TerminalPaintCache {
    shaped: ShapedRows,
    images: ImageCache,
}

#[cfg(feature = "window")]
fn present_buffer(
    window: &Window,
    buffer: softbuffer::Buffer<'_, Arc<Window>, Arc<Window>>,
) -> Result<(), softbuffer::SoftBufferError> {
    window.pre_present_notify();
    buffer.present()
}

#[cfg(feature = "window")]
pub struct StartupPresenter {
    _context: Context<Arc<Window>>,
    surface: Surface<Arc<Window>, Arc<Window>>,
    painter: Painter,
    font_state: Arc<()>,
    ime_cursor_area: Option<(f32, f32, f32, f32)>,
}

#[cfg(feature = "window")]
impl StartupPresenter {
    /// Use the application's start time to keep blink and animation phases
    /// consistent if the host later hands the window to the GPU renderer.
    pub fn new(
        window: Arc<Window>,
        mut font_system: FontSystem,
        scale_factor: f64,
        gutter_enabled: bool,
        app_started: Instant,
    ) -> Option<Self> {
        let context = match Context::new(window.clone()) {
            Ok(context) => context,
            Err(err) => {
                warn!("startup presenter: context init failed: {err}");
                return None;
            }
        };
        let surface = match Surface::new(&context, window) {
            Ok(surface) => surface,
            Err(err) => {
                warn!("startup presenter: surface init failed: {err}");
                return None;
            }
        };

        if scale_factor != 1.0 {
            font_system.set_scale_factor(scale_factor as f32);
        }

        Some(Self {
            _context: context,
            surface,
            painter: Painter::new(font_system, app_started, gutter_enabled),
            font_state: Arc::default(),
            ime_cursor_area: None,
        })
    }

    pub fn sync_loaded_fonts(&mut self) -> bool {
        let generation = self.painter.font_system.font_generation();
        let changed = self.painter.font_system.sync_loaded_fonts();
        if changed {
            self.font_state = Arc::default();
        }
        if generation != self.painter.font_system.font_generation() {
            self.painter.glyph_cache.clear();
        }
        changed
    }

    pub fn font_system(&self) -> &FontSystem {
        &self.painter.font_system
    }

    /// Compare with `Arc::ptr_eq` to detect installed font changes, including
    /// fallback updates that preserve cell dimensions and glyph rasters.
    pub fn font_state(&self) -> &Arc<()> {
        &self.font_state
    }

    pub fn recreate_surface(
        &mut self,
        window: Arc<Window>,
    ) -> Result<(), softbuffer::SoftBufferError> {
        self.surface = Surface::new(&self._context, window)?;
        Ok(())
    }

    /// Map the window so the compositor can configure it before a child starts.
    pub fn present_initial_surface(
        &mut self,
        window: &Window,
    ) -> Result<(), softbuffer::SoftBufferError> {
        self.present_background(window).map(|_| ())
    }

    pub fn present_background(
        &mut self,
        window: &Window,
    ) -> Result<Option<Instant>, softbuffer::SoftBufferError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        self.surface.resize(width, height)?;
        let mut buffer = self.surface.buffer_mut()?;
        let (_, deadline) = paint_background(
            self.painter.background.as_mut(),
            &mut buffer,
            width.get() as usize,
            height.get() as usize,
            0,
        );
        present_buffer(window, buffer)?;
        Ok(deadline)
    }

    /// Grid size after reserving space for the gutter and the tab bar.
    pub fn grid_dimensions(
        &self,
        size: winit::dpi::PhysicalSize<u32>,
    ) -> (u32, u32) {
        startup_grid_dimensions(&self.painter.font_system, self.painter.gutter_enabled, size)
    }

    pub fn set_layout(
        &mut self,
        fonts: FontSystem,
        gutter: bool,
    ) {
        self.painter.replace_fonts(fonts);
        self.painter.gutter_enabled = gutter;
        self.font_state = Arc::default();
    }

    /// Hold one frame until the GPU takes over or the software loop calls
    /// `set_background` to start the animation clock.
    pub fn set_startup_background(
        &mut self,
        path: PathBuf,
        dim: f32,
        mut playback: BackgroundPlayback,
        frame: Option<Arc<BackgroundFrame>>,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        playback.set_active(false);
        self.painter.background = Some(CachedBackground {
            path,
            playback,
            frame,
            dim,
            startup: true,
            scaled: ScaledWallpaper::default(),
        });
    }

    pub fn set_background(
        &mut self,
        background: Option<(PathBuf, Option<BackgroundPlayback>)>,
        dim: f32,
        replace: bool,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        if !replace
            && let Some(current) = &mut self.painter.background
            && background
                .as_ref()
                .is_some_and(|(path, _)| *path == current.path)
            && current.playback.is_usable()
        {
            current.set_dim(dim);
            return;
        }
        self.painter.background = background.and_then(|(path, playback)| {
            let mut playback = playback?;
            playback.set_active(dim != 0.0);
            Some(CachedBackground {
                path,
                playback,
                frame: None,
                dim,
                startup: false,
                scaled: ScaledWallpaper::default(),
            })
        });
    }

    pub fn notify_bell(&mut self) {
        self.painter.bell_started = Some(Instant::now());
    }

    pub fn set_prepared_background(
        &mut self,
        path: PathBuf,
        dim: f32,
        mut playback: BackgroundPlayback,
        first: Arc<BackgroundFrame>,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        playback.set_active(dim != 0.0);
        self.painter.background = Some(CachedBackground {
            path,
            playback,
            frame: Some(first),
            dim,
            startup: false,
            scaled: ScaledWallpaper::default(),
        });
    }

    pub fn present(
        &mut self,
        window: &Arc<Window>,
        tab_id: TabId,
        snap: TermSnapshot,
        visible_images: Vec<VisibleImage>,
        sampled_at: Instant,
        mode: TerminalFrameMode,
        tabs: &[TabBarEntry<'_>],
        new_tab_text: SmolStr,
        hovered_button: Option<TabBarHover>,
        tab_context_menu: Option<&TabContextMenu>,
        gutter_popup: Option<&GutterPopup>,
        command_editor: Option<&commands41::CommandLineView>,
        overlays: &Overlays,
        maximized: bool,
        captured_selection: Option<Arc<terminal41::selection::CapturedSelection>>,
    ) -> Result<Option<Instant>, softbuffer::SoftBufferError> {
        self.present_frame(
            window,
            TerminalFrame {
                tab_id,
                snapshot: &snap,
                images: &visible_images,
                mode,
                blink_sampled_at: sampled_at,
                selection: captured_selection.as_ref(),
            },
            FrameChrome {
                tabs,
                new_tab_text,
                hovered_button,
                maximized,
                tab_menu: tab_context_menu.map(|menu| (menu.x, menu.hovered_item)),
                gutter_popup,
                command_editor,
            },
            overlays,
        )
    }

    pub fn present_frame(
        &mut self,
        window: &Arc<Window>,
        terminal: TerminalFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: &Overlays,
    ) -> Result<Option<Instant>, softbuffer::SoftBufferError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);

        if let Err(err) = self.surface.resize(width, height) {
            warn!("startup presenter: resize failed: {err}");
            return Err(err);
        }
        let mut buffer = match self.surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(err) => {
                warn!("startup presenter: buffer acquisition failed: {err}");
                return Err(err);
            }
        };

        let overlays = overlays.resolve();
        let painted = self.painter.draw(
            buffer.as_mut(),
            size,
            terminal,
            &overlays,
            StartupChrome {
                sampled_at: None,
                frame: chrome,
            },
        );
        let presented = present_buffer(window, buffer);
        overlays.record_dialog_presentation(
            if presented.is_ok() {
                DialogPresentation::Complete
            } else {
                DialogPresentation::Failed
            },
            painted.consent_geometry,
            painted.gutter_px,
            Instant::now(),
        );
        if let Err(err) = presented {
            warn!("startup presenter: present failed: {err}");
            self.painter.invalidate();
            return Err(err);
        }

        if let Some(area) = painted.ime_anchor
            && self.ime_cursor_area != Some(area)
        {
            let (x, y, cell_w, cell_h) = area;
            window.set_ime_cursor_area(
                winit::dpi::PhysicalPosition::new(x as f64, y as f64),
                winit::dpi::PhysicalSize::new(cell_w as f64, cell_h as f64),
            );
            self.ime_cursor_area = Some(area);
        }

        Ok(painted.next_redraw)
    }
}

struct PaintedFrame {
    ime_anchor: Option<renderer41::overlay::ImeAnchor>,
    #[cfg(feature = "window")]
    consent_geometry: renderer41::card::ConsentGeometry,
    #[cfg(any(feature = "window", test))]
    gutter_px: f32,
    next_redraw: Option<Instant>,
}

#[derive(Default)]
struct StartupChrome<'a> {
    // A retained terminal scene freezes blink, but the window's tabs and
    // bell must keep advancing. Embedders can supply their own frame clock.
    sampled_at: Option<Instant>,
    frame: FrameChrome<'a>,
}

fn paint_frame(
    buffer: &mut [u32],
    size: winit::dpi::PhysicalSize<u32>,
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    terminal: &mut TerminalPaintCache,
    rows: &[Arc<RowSnapshot>],
    frame: StartupFrame<'_>,
    mode: TerminalFrameMode,
    app_started: Instant,
    gutter_enabled: bool,
    background: Option<&mut CachedBackground>,
    bell_started: Option<Instant>,
    overlays: &ResolvedOverlays<'_>,
    chrome: StartupChrome<'_>,
) -> PaintedFrame {
    let StartupChrome {
        sampled_at,
        frame: chrome,
    } = chrome;
    let FrameChrome {
        tabs,
        new_tab_text,
        hovered_button,
        tab_menu,
        gutter_popup,
        command_editor,
        maximized,
    } = chrome;
    let cell_w = font_system.cell_width() as i32;
    let cell_h = font_system.cell_height() as i32;
    let gutter = if gutter_enabled {
        compute_gutter_width(font_system.cell_width())
    } else {
        0
    };
    let snap = frame.snap;
    let chrome = overlays.resolve_chrome(
        snap,
        mode.is_frozen(),
        tab_menu,
        gutter_popup,
        command_editor,
    );
    let mut layout =
        FrameLayout::for_snapshot(font_system, gutter, !tabs.is_empty(), size.height, snap);
    layout.block_y_offset = frame.block_y_offset_rows as f32 * layout.cell_h;
    let mut ordered_images: Vec<_> = frame.visible_images.iter().collect();
    let images = order_image_layers(&mut ordered_images, &layout);

    let width = size.width.max(1) as usize;
    let height = size.height.max(1) as usize;
    let image_clip = layout.terminal_image_clip(snap, width as f32, height as f32);
    let tab_bar_h = layout.tab_bar_h.round() as i32;

    let base = renderer41::paint::background_paint(
        renderer41::paint::terminal_base_paint(snap),
        255,
        false,
    );
    let (has_wallpaper, background_deadline) =
        paint_background(background, buffer, width, height, pack_rgb(base.color));
    let tab_sampled_at = sampled_at.unwrap_or_else(Instant::now);
    let tab_bar = paint_tab_bar(
        font_system,
        glyph_cache,
        snap,
        buffer,
        tabs,
        new_tab_text,
        cell_w,
        width,
        height,
        tab_bar_h,
        hovered_button,
        maximized,
        tab_sampled_at.duration_since(app_started),
    );
    let mut deep_image_rects = Vec::new();
    images::paint_images(
        &mut terminal.images,
        buffer,
        width,
        height,
        images.behind_background,
        &layout,
        image_clip,
        (!has_wallpaper).then_some(&mut deep_image_rects),
    );
    let deep_image_coverage = renderer41::paint::ImageCoverage::new(deep_image_rects);
    let cursor = terminal_cursor(snap, chrome.command_editor, frame.cursor_blink_off)
        .map(|cursor| rows::VisibleCursor::new(snap, cursor));
    let row_paint = RowPaint {
        snap,
        rows,
        layout: &layout,
        width,
        height,
        has_wallpaper,
    };
    rows::paint_backgrounds(buffer, &row_paint, cursor.as_ref(), &deep_image_coverage);
    images::paint_images(
        &mut terminal.images,
        buffer,
        width,
        height,
        images.between_background_and_text,
        &layout,
        image_clip,
        None,
    );
    rows::paint_content(
        buffer,
        &row_paint,
        cursor.as_ref(),
        font_system,
        glyph_cache,
        &mut terminal.shaped,
        frame.blink_off,
        frame.rapid_blink_off,
    );

    if layout.gutter_px > 0.0 {
        paint_gutter_markers(buffer, width, height, snap, rows, &layout);
    }
    rows::paint_cursor_overlay(buffer, &row_paint, cursor.as_ref());
    images::paint_images(
        &mut terminal.images,
        buffer,
        width,
        height,
        images.above_text,
        &layout,
        image_clip,
        None,
    );
    let bell_deadline = bell_started.and_then(|started| {
        let sampled_at = tab_sampled_at;
        let alpha = renderer41::frame_state::bell_flash_alpha(
            sampled_at.saturating_duration_since(started),
        )?;
        let bell = renderer41::paint::bell_color(snap, alpha);
        fill_rect_rgba(
            buffer,
            width,
            height,
            rect_i32(0.0, 0.0, width as f32, height as f32),
            bell.color,
            bell.alpha,
        );
        Some(sampled_at + Duration::from_millis(16))
    });

    let chrome_layout = FrameLayout {
        // Dialog fit checks and open menus use the window's input geometry.
        gutter_px: gutter as f32,
        cell_w: cell_w as f32,
        cell_h: cell_h as f32,
        ..layout
    };
    paint_status_line_chrome(
        font_system,
        glyph_cache,
        snap,
        buffer,
        width,
        height,
        &layout,
    );
    let mut overlay_painter = overlays::OverlayPainter {
        font_system,
        glyph_cache,
        buffer,
        width,
        height,
    };
    let terminal_anchor =
        overlay_painter.paint_terminal(snap, &layout, overlays.terminal_preedit());
    if let Some(command_editor) = chrome.completion_editor {
        paint_command_editor(
            overlay_painter.font_system,
            overlay_painter.glyph_cache,
            snap,
            rows,
            command_editor,
            &layout,
            overlay_painter.buffer,
            width,
            height,
        );
    }
    if chrome.show_tab_tooltip
        && let Some(tooltip) = tab_bar.tooltip.as_ref()
    {
        paint_tab_tooltip(
            overlay_painter.font_system,
            overlay_painter.glyph_cache,
            snap,
            overlay_painter.buffer,
            width,
            height,
            tooltip,
            tab_bar_h,
        );
    }
    if let Some(pointer) = chrome.image_tooltip_pointer
        && let Some(tooltip) = renderer41::overlay::image_tooltip(
            frame.visible_images,
            pointer,
            &layout,
            &snap.palette,
            (width as f32, height as f32),
            image_clip,
            overlay_painter.font_system,
        )
    {
        overlay_painter.paint(tooltip, &layout);
    }
    if gutter > 0
        && let Some(popup) = chrome.gutter_popup
    {
        paint_gutter_popup(
            font_system,
            glyph_cache,
            snap,
            buffer,
            width,
            height,
            popup,
            gutter as i32,
            cell_w,
            cell_h,
            tab_bar_h,
        );
    }
    if let Some(menu) = chrome.tab_menu {
        paint_tab_context_menu(
            font_system,
            glyph_cache,
            snap,
            buffer,
            width,
            height,
            menu,
            cell_w,
            cell_h,
            tab_bar_h,
        );
    }
    let dialog_anchor = overlays::OverlayPainter {
        font_system,
        glyph_cache,
        buffer,
        width,
        height,
    }
    .paint_top(overlays, &chrome_layout, &snap.palette);

    #[cfg(feature = "window")]
    let consent_geometry = renderer41::card::ConsentGeometry {
        cell: (chrome_layout.cell_w, chrome_layout.cell_h),
        surface: (width as f32, height as f32),
        tab_bar_h: chrome_layout.tab_bar_h,
    };
    let spark_deadline = tab_bar.spark_animates.then(|| {
        tab_sampled_at
            + duration_until_next_phase(
                tab_sampled_at.duration_since(app_started),
                TAB_SPARK_INTERVAL,
            )
    });
    PaintedFrame {
        ime_anchor: overlays.ime_anchor(dialog_anchor, terminal_anchor),
        #[cfg(feature = "window")]
        consent_geometry,
        #[cfg(any(feature = "window", test))]
        gutter_px: chrome_layout.gutter_px,
        next_redraw: spark_deadline
            .into_iter()
            .chain(background_deadline)
            .chain(bell_deadline)
            .min(),
    }
}

pub fn startup_grid_dimensions(
    fonts: &FontSystem,
    gutter_enabled: bool,
    size: winit::dpi::PhysicalSize<u32>,
) -> (u32, u32) {
    window_grid_dimensions(fonts, gutter_enabled, (size.width, size.height))
}

impl TerminalFrameCache {
    fn prepare_frame<'a>(
        &mut self,
        terminal: &TerminalFrame<'a>,
        started: Instant,
    ) -> StartupFrame<'a> {
        let snap = terminal.snapshot;
        let mode = terminal.mode;
        self.paint.images.set_tab(terminal.tab_id);
        let frozen = mode.is_frozen();
        if self.frozen != frozen || matches!(mode, TerminalFrameMode::Frozen { refresh_rows: true })
        {
            self.rows.invalidate();
        }
        self.frozen = frozen;
        // Only the rows in the snapshot count toward command block height.
        let block_y_offset_rows = terminal_block_y_offset_rows(&snap.rows, snap);
        match self
            .rows
            .update_with_selection(terminal.tab_id, snap, terminal.selection)
        {
            RowChanges::Reset => {
                self.paint.shaped.clear();
                self.row_blinks.clear();
                self.row_blinks.resize(self.rows.rows().len(), None);
            }
            RowChanges::Updated(indices) => {
                for &index in indices {
                    self.paint.shaped.invalidate(index);
                    self.row_blinks[index] = None;
                }
            }
        }
        build_startup_frame(
            snap,
            terminal.images,
            block_y_offset_rows,
            terminal.blink_sampled_at.duration_since(started),
        )
    }
}

fn build_startup_frame<'a>(
    snap: &'a TermSnapshot,
    visible_images: &'a [VisibleImage],
    block_y_offset_rows: u32,
    elapsed: Duration,
) -> StartupFrame<'a> {
    let blink_off = blink_phase_off(elapsed, TEXT_BLINK_HALF_PERIOD);
    let rapid_blink_off = blink_phase_off(elapsed, RAPID_TEXT_BLINK_HALF_PERIOD);
    let cursor_blink_off = cursor_blink_phase_off(elapsed);
    StartupFrame {
        snap,
        visible_images,
        block_y_offset_rows,
        cursor_blink_off,
        blink_off,
        rapid_blink_off,
    }
}

fn next_startup_redraw_deadline(
    frame: &StartupFrame<'_>,
    rows: &[Arc<RowSnapshot>],
    row_blinks: &mut [Option<CellAttrs>],
    started: Instant,
    frame_time: Instant,
) -> Option<Instant> {
    let elapsed = frame_time.duration_since(started);
    let cursor_deadline =
        terminal_cursor_blinks(frame.snap).then(|| cursor_blink_phase(frame_time, elapsed).1);
    let text_blink = visible_blink_attrs(frame.snap, rows, row_blinks);
    cursor_deadline
        .into_iter()
        .chain(next_text_blink_deadline(frame_time, elapsed, text_blink))
        .chain(
            frame
                .visible_images
                .iter()
                .filter_map(|image| image.next_frame_in)
                .map(|delay| frame_time + delay),
        )
        .min()
}

fn visible_blink_attrs(
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    row_blinks: &mut [Option<CellAttrs>],
) -> CellAttrs {
    debug_assert_eq!(rows.len(), row_blinks.len());
    let both = CellAttrs::BLINK | CellAttrs::RAPID_BLINK;
    let mut attrs = CellAttrs::empty();
    // DEC policy can change without replacing any rows. Cache only the raw
    // flags.
    if !blink_animation_enabled(snap, both) {
        return attrs;
    }
    for (row, cached) in rows.iter().zip(row_blinks) {
        attrs |= *cached.get_or_insert_with(|| row_blink_attrs(snap, row));
        if attrs == both {
            break;
        }
    }
    attrs
}

fn paint_gutter_popup(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    popup: &GutterPopup,
    gutter_w: i32,
    cell_w: i32,
    cell_h: i32,
    tab_bar_h: i32,
) {
    let layout = GutterPopupLayout::new(
        popup,
        (cell_w as f32, cell_h as f32),
        tab_bar_h as f32,
        gutter_w as f32,
        (width as f32, height as f32),
    );

    let style = CardStyle::new(&snap.palette, cell_h as f32);
    paint_card_spans(buffer, width, height, card_paint(layout.bounds(), &style));

    let text_x = layout.text_x();
    for row in layout.paint_rows(&style) {
        if row.highlighted {
            paint_card_spans(
                buffer,
                width,
                height,
                card_item_paint(row.bounds, &style, style.highlight),
            );
        }

        let painter = overlays::OverlayPainter {
            font_system,
            glyph_cache,
            buffer,
            width,
            height,
        };
        paint_context_menu_label(painter, row.label, row.text_color, text_x, row.bounds);
    }
}

fn paint_tab_context_menu(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    (menu_x, hovered_item): (f32, Option<usize>),
    cell_w: i32,
    cell_h: i32,
    menu_y: i32,
) {
    let layout = TabMenuLayout::new(
        menu_x,
        (cell_w as f32, cell_h as f32),
        menu_y as f32,
        (width as f32, height as f32),
    );
    let style = CardStyle::new(&snap.palette, cell_h as f32);
    paint_card_spans(buffer, width, height, card_paint(layout.bounds(), &style));

    let text_x = layout.text_x();
    for row in layout.paint_rows(hovered_item) {
        if row.highlighted {
            paint_card_spans(
                buffer,
                width,
                height,
                card_item_paint(row.bounds, &style, style.highlight),
            );
        }

        let painter = overlays::OverlayPainter {
            font_system,
            glyph_cache,
            buffer,
            width,
            height,
        };
        paint_context_menu_label(painter, row.label, style.text, text_x, row.bounds);
    }
}

fn paint_context_menu_label(
    mut painter: overlays::OverlayPainter<'_>,
    text: &str,
    color: Srgb<u8>,
    x: f32,
    (_, y, _, row_h): (f32, f32, f32, f32),
) {
    let label = renderer41::overlay::Label {
        cells: renderer41::text::chrome_cells(text, usize::MAX),
        x,
        y,
        color,
        round_y_up: false,
    };
    painter.paint_label(
        label,
        painter.font_system.cell_width() as f32,
        painter.font_system.baseline_offset(),
        Some((y, y + row_h)),
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_command_editor(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    editor: &commands41::CommandLineView,
    layout: &FrameLayout,
    buffer: &mut [u32],
    width: usize,
    height: usize,
) {
    let style = CardStyle::new(&snap.palette, font_system.cell_height() as f32);
    for paint in command_completion(snap, rows, editor, layout, &style, font_system) {
        match paint {
            CompletionPaint::Rects(rects) => paint_card_spans(buffer, width, height, rects),
            CompletionPaint::Label { label, .. } => {
                overlays::OverlayPainter {
                    font_system,
                    glyph_cache,
                    buffer,
                    width,
                    height,
                }
                .paint_label(label, layout.cell_w, layout.baseline, None);
            }
        }
    }
}

fn paint_status_line_chrome(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: &FrameLayout,
) {
    let Some(row) = snap.status_line_row else {
        return;
    };
    let top = snapshot_row_y(row, snap, layout);
    let (y, cell_h) = pixel_span(top, top + layout.cell_h);
    let color = status_line_chrome_color(snap);
    let border_color = pack_rgb(color);
    let total_w = width as i32;
    let border = renderer41::layout::status_border_thickness(layout.cell_h) as i32;
    fill_rect(buffer, width, height, 0, y, total_w, border, border_color);
    fill_rect(
        buffer,
        width,
        height,
        0,
        y + cell_h - border,
        total_w,
        border,
        border_color,
    );
    fill_rect(buffer, width, height, 0, y, border, cell_h, border_color);
    fill_rect(
        buffer,
        width,
        height,
        total_w - border,
        y,
        border,
        cell_h,
        border_color,
    );

    if layout.gutter_px <= 0.0 {
        return;
    }
    let Some(glyph) = status_line_marker_glyph(font_system) else {
        return;
    };
    let raster = glyph_cache.get_or_rasterize(
        font_system,
        GlyphRasterRequest::unscaled(&glyph, [color.red, color.green, color.blue]),
    );
    let Some(rect) = status_line_marker_rect(layout, top, raster.width, raster.height) else {
        return;
    };
    blit_glyph_region(
        buffer,
        width,
        height,
        (rect.left..rect.right, 0.0..raster.width as f32),
        (rect.top..rect.bottom, 0.0..raster.height as f32),
        &raster,
        color,
        (0.0, 0.0),
    );
}

fn paint_gutter_markers(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    layout: &FrameLayout,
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
        );
    }
}

fn paint_card_spans(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    paint: Vec<CardPaint>,
) {
    for CardPaint {
        rect: (x, y, w, h),
        color,
        alpha,
    } in paint
    {
        fill_rect_rgba(buffer, width, height, rect_i32(x, y, w, h), color, alpha);
    }
}

#[cfg(test)]
mod tests {
    use terminal41::RowSnapshot;

    use super::*;

    pub(super) fn test_frame<'a>(
        snapshot: &'a TermSnapshot,
        images: &'a [VisibleImage],
        blink_sampled_at: Instant,
    ) -> TerminalFrame<'a> {
        TerminalFrame {
            tab_id: TabId(1),
            snapshot,
            images,
            mode: TerminalFrameMode::Live,
            blink_sampled_at,
            selection: None,
        }
    }

    #[test]
    fn bell_expires_while_the_scene_time_is_unchanged() {
        let scene_time = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(18.0, 1), scene_time);
        let bell = scene_time + Duration::from_millis(50);
        painter.bell(bell);
        let mut draw = |now| {
            let mut pixels = vec![0; 9 * 18];
            let frame = painter.draw(
                &mut pixels,
                winit::dpi::PhysicalSize::new(9, 18),
                test_frame(&test_snapshot(1, 1, &[0]), &[], scene_time),
                &Overlays::default().resolve(),
                StartupChrome {
                    sampled_at: Some(now),
                    ..StartupChrome::default()
                },
            );
            frame.next_redraw
        };
        assert!(draw(bell).is_some_and(|wake| wake > bell));
        assert_eq!(draw(bell + Duration::from_secs(1)), None);
    }

    #[test]
    fn owned_pixels_match_the_window_paint_pass_after_invalidation() {
        let now = Instant::now();
        let fonts = FontSystem::embedded(18.0, 1);
        let width = fonts.cell_width() * 80;
        let height = fonts.cell_height() * 24;
        let mut term = terminal41::test_support::TestTerm::new(
            80,
            24,
            0,
            fonts.cell_height(),
            fonts.cell_width(),
        );
        term.process(b"\x1b[1;38;2;255;92;47mterm41\x1b[0m\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;7R");
        let snap = terminal41::snapshot_at(&mut term.inner, now);
        let mut window = Painter::new(fonts.fork(), now, false);
        let mut expected = vec![0; (width * height) as usize];
        let frame = window.draw(
            &mut expected,
            winit::dpi::PhysicalSize::new(width, height),
            test_frame(&snap, &[], now),
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        let mut painter = Painter::terminal(fonts, now);
        for failed in [false, false, true] {
            if failed {
                painter.invalidate();
            }
            let mut pixels = vec![u32::MAX; expected.len()];
            let result = painter
                .paint(&mut pixels, width, height, snap.clone(), vec![], now)
                .unwrap();
            assert_eq!(result.ime_anchor, frame.ime_anchor);
            assert_eq!(result.next_redraw, frame.next_redraw);
            assert_eq!(pixels, expected);
        }
    }

    // cargo test --release -p renderer-sw41 software_redraw -- --ignored
    // --nocapture
    #[test]
    #[ignore = "release benchmark"]
    fn software_redraw() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let size =
            winit::dpi::PhysicalSize::new(200 * fonts.cell_width(), 60 * fonts.cell_height());
        let mut pixels = vec![0; (size.width * size.height) as usize];
        let mut first = test_snapshot(200, 60, &(0..60).collect::<Vec<_>>());
        first.cursor = Some((0, 0));
        first.cursor_style.shape = config41::CursorShape::Block;
        for row in &mut first.rows {
            for (cell, ch) in Arc::make_mut(row)
                .cells
                .iter_mut()
                .zip("let value = 123; ".chars().cycle())
            {
                *cell = SmolStr::from(ch.to_string());
            }
        }
        for changed in [0, 1, 60] {
            let mut second = first.clone();
            second.cursor = Some((0, 1));
            for row in second.rows.iter_mut().take(changed) {
                let row = Arc::make_mut(row);
                row.generation += 1;
                row.cells[0] = "X".into();
            }
            let mut terminal = TerminalFrameCache::default();
            let mut rasters = GlyphCache::new();
            let now = Instant::now();
            let mut samples = Vec::new();
            let mut warmup_misses = 0;
            for i in 0..110 {
                let snap = if i % 2 == 0 { &first } else { &second };
                let start = Instant::now();
                let frame = terminal.prepare_frame(&test_frame(snap, &[], now), now);
                paint_frame(
                    &mut pixels,
                    size,
                    &mut fonts,
                    &mut rasters,
                    &mut terminal.paint,
                    terminal.rows.rows(),
                    frame,
                    TerminalFrameMode::Live,
                    now,
                    false,
                    None,
                    None,
                    &Overlays::default().resolve(),
                    StartupChrome::default(),
                );
                std::hint::black_box(&pixels);
                if i == 9 {
                    warmup_misses = terminal.paint.shaped.benchmark_stats().0;
                }
                if i >= 10 {
                    samples.push(start.elapsed());
                }
            }
            samples.sort_unstable();
            let (misses, bytes) = terminal.paint.shaped.benchmark_stats();
            eprintln!(
                "200x60 moving cursor, {changed} changed rows: median {:?}, p95 {:?}, {} rows \
                 shaped/frame, {bytes} glyph bytes retained",
                samples[50],
                samples[94],
                (misses - warmup_misses) / samples.len()
            );
        }
    }

    #[test]
    #[cfg(feature = "window")]
    fn scaled_wallpaper_uses_the_frame_sequence_dimensions_dimming_and_backing() {
        let frame = BackgroundFrame {
            known_opaque: false,
            width: 2,
            height: 1,
            pixels: vec![255, 0, 0, 128, 0, 0, 0, 0],
            delay: None,
        };
        let next = BackgroundFrame {
            pixels: vec![0, 255, 0, 128, 0, 0, 0, 0],
            ..frame
        };
        let key = WallpaperKey {
            sequence: 1,
            width: 2,
            height: 1,
            dim: 0.5,
            backing: 0x0000ff,
        };
        for (changed, source) in [
            (WallpaperKey { sequence: 2, ..key }, &next),
            (WallpaperKey { width: 3, ..key }, &frame),
            (WallpaperKey { height: 2, ..key }, &frame),
            (
                WallpaperKey {
                    width: 1,
                    height: 2,
                    ..key
                },
                &frame,
            ),
            (WallpaperKey { dim: 1.0, ..key }, &frame),
            (
                WallpaperKey {
                    backing: 0xffffff,
                    ..key
                },
                &frame,
            ),
        ] {
            let mut scaled = ScaledWallpaper::default();
            let mut first = [0; 2];
            assert!(paint_live_wallpaper(&mut scaled, &mut first, &frame, key));
            assert_eq!(first, [0x40007f, 0x0000ff]);
            let mut warm = [0xff00ff; 2];
            assert!(paint_live_wallpaper(&mut scaled, &mut warm, &frame, key));
            assert_eq!(warm, first);

            let mut expected = vec![changed.backing; changed.width * changed.height];
            paint_scaled_wallpaper(
                &mut expected,
                changed.width,
                changed.height,
                source,
                changed.dim,
            );
            assert_ne!(expected, first);
            let mut redrawn = vec![0; expected.len()];
            assert!(paint_live_wallpaper(
                &mut scaled,
                &mut redrawn,
                source,
                changed
            ));
            assert_eq!(redrawn, expected);
        }
    }

    #[test]
    #[cfg(feature = "window")]
    fn scaled_wallpaper_drops_the_previous_surface_when_the_window_exceeds_the_limit() {
        let mut scaled = ScaledWallpaper::default();
        let key = WallpaperKey {
            sequence: 1,
            width: 2,
            height: 1,
            dim: 1.0,
            backing: 0,
        };
        scaled.store(key, &[0; 2]);
        let width = 4097;
        let height = 2048;
        let pixels = vec![0; width * height];
        scaled.store(
            WallpaperKey {
                width,
                height,
                ..key
            },
            &pixels,
        );
        assert!(scaled.key.is_none());
        assert!(scaled.pixels.is_empty());
    }

    #[test]
    #[cfg(feature = "window")]
    fn startup_paints_the_preview_until_playback_supplies_pixels() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
        let playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let mut background = CachedBackground {
            path,
            playback,
            frame: Some(Arc::new(BackgroundFrame {
                known_opaque: false,
                width: 4,
                height: 1,
                pixels: vec![
                    0, 0, 0, 255, 200, 100, 40, 255, 120, 40, 20, 255, 0, 0, 0, 255,
                ],
                delay: None,
            })),
            dim: 0.5,
            startup: true,
            scaled: ScaledWallpaper::default(),
        };
        let mut buffer = [0; 2];
        assert_eq!(background.paint(&mut buffer, 2, 1, 0), (true, None));
        assert_eq!(buffer, [0x643214, 0x3c140a]);
        assert!(background.scaled.key.is_none());
        let live = background.playback.clone().first_frame().unwrap();
        background.set_dim(0.5);
        assert!(background.paint(&mut buffer, 2, 1, 0).0);
        assert!(Arc::ptr_eq(background.frame.as_ref().unwrap(), &live));
        assert_eq!(background.scaled.pixels.as_ref(), &buffer);
    }

    #[cfg(feature = "oxideav")]
    #[test]
    #[cfg(feature = "window")]
    fn hidden_wallpaper_retains_frame_without_scheduling_redraw() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../image41/tests/fixtures/vp8-25fps.webm");
        let mut playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let first = playback.first_frame().unwrap();
        let mut background = CachedBackground {
            path,
            playback,
            frame: Some(first.clone()),
            dim: 0.0,
            startup: false,
            scaled: ScaledWallpaper::default(),
        };
        let mut buffer = [0; 1];
        assert_eq!(background.paint(&mut buffer, 1, 1, 0), (false, None));
        assert!(Arc::ptr_eq(background.frame.as_ref().unwrap(), &first));
        background.set_dim(f32::EPSILON / 2.0);
        let (visible, deadline) = background.paint(&mut buffer, 1, 1, 0);
        assert!(visible);
        assert!(deadline.is_some());
        background.set_dim(0.0);
        assert_eq!(background.paint(&mut buffer, 1, 1, 0), (false, None));
        assert_eq!(buffer, [0]);
        assert!(background.scaled.pixels.is_empty());
    }

    #[cfg(all(feature = "oxideav", feature = "window"))]
    #[test]
    fn background_only_paint_requests_redraw_only_after_preview() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../image41/tests/fixtures/vp8-25fps.webm");
        let mut playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let first = playback.first_frame().unwrap();
        let mut background = CachedBackground {
            path,
            playback,
            frame: Some(first),
            dim: 1.0,
            startup: true,
            scaled: ScaledWallpaper::default(),
        };
        let mut buffer = vec![0; 16 * 16];
        assert_eq!(
            paint_background(Some(&mut background), &mut buffer, 16, 16, 0),
            (true, None)
        );
        background.set_dim(1.0);
        let (painted, deadline) = paint_background(Some(&mut background), &mut buffer, 16, 16, 0);
        assert!(painted);
        assert!(deadline.is_some());
    }

    #[test]
    fn command_completion_floors_fractional_glyph_positions() {
        let mut snap = test_snapshot(4, 2, &[0]);
        snap.input_caret = Some((0, 0));
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut cache = GlyphCache::new();
        let editor = commands41::CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: commands41::CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: Some("H".into()),
            candidates: Vec::new(),
            candidate_index: 0,
        };
        let mut layout = FrameLayout::new(&fonts, 0, false, 64);
        let tab_bar_h = 8.0 + layout.baseline.ceil() - layout.baseline;
        let mut paint = |offset_x: f32, offset_y: f32| {
            let mut buffer = [0; 64 * 64];
            layout.gutter_px = 4.0 + offset_x;
            layout.tab_bar_h = tab_bar_h + offset_y;
            paint_command_editor(
                &mut fonts,
                &mut cache,
                &snap,
                &snap.rows,
                &editor,
                &layout,
                &mut buffer,
                64,
                64,
            );
            buffer
        };
        let whole = paint(0.0, 0.0);
        assert!(whole.iter().any(|&pixel| pixel != 0));
        assert_eq!(paint(0.75, 0.0), whole);
        assert_eq!(paint(0.0, 0.75), whole);
        assert_ne!(paint(1.0, 0.0), whole);
        assert_ne!(paint(0.0, 1.0), whole);
    }

    #[test]
    fn tab_menu_uses_the_same_label_colors_in_reverse_video() {
        let mut snap = test_snapshot(40, 12, &[0]);
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut glyphs = GlyphCache::new();
        let menu = TabContextMenu {
            tab_id: renderer41::TabId(1),
            x: 24.0,
            hovered_item: None,
        };
        let mut paint = |snap: &TermSnapshot| {
            let mut buffer = vec![0; 440 * 200];
            let cell_w = fonts.cell_width() as i32;
            let cell_h = fonts.cell_height() as i32;
            paint_tab_context_menu(
                &mut fonts,
                &mut glyphs,
                snap,
                &mut buffer,
                440,
                200,
                (menu.x, menu.hovered_item),
                cell_w,
                cell_h,
                20,
            );
            buffer
        };
        let normal = paint(&snap);
        snap.screen_reverse = true;
        assert_eq!(paint(&snap), normal);
    }

    #[test]
    fn short_tab_menu_paints_each_label_within_its_action_row() {
        let snap = test_snapshot(40, 12, &[0]);
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut glyphs = GlyphCache::new();
        let menu = TabContextMenu {
            tab_id: renderer41::TabId(1),
            x: 24.0,
            hovered_item: None,
        };
        let cell_w = fonts.cell_width() as i32;
        let cell_h = fonts.cell_height() as i32;
        let (width, height) = (440, 36);
        let mut buffer = vec![0; width * height];
        paint_tab_context_menu(
            &mut fonts,
            &mut glyphs,
            &snap,
            &mut buffer,
            width,
            height,
            (menu.x, menu.hovered_item),
            cell_w,
            cell_h,
            20,
        );

        let layout = TabMenuLayout::new(
            menu.x,
            (cell_w as f32, cell_h as f32),
            20.0,
            (width as f32, height as f32),
        );
        let style = CardStyle::new(&snap.palette, cell_h as f32);
        let surface = raster::pack_rgb(style.surface);
        for (_, (x, y, _, row_h)) in layout.item_rows() {
            // Sample inside the card and across the first word of the label.
            let left = x as usize + cell_w as usize;
            let right = left + 5 * cell_w as usize;
            let painted = (y as usize + 1..(y + row_h) as usize - 1).any(|py| {
                buffer[py * width + left..py * width + right]
                    .iter()
                    .any(|&pixel| pixel != surface)
            });
            assert!(painted, "missing menu label at y={y}");
        }
    }

    #[test]
    fn preedit_and_candidate_anchor_use_the_wide_cursor_column() {
        let mut snap = test_snapshot(8, 1, &[0]);
        snap.input_caret = Some((0, 2));
        Arc::make_mut(&mut snap.rows[0]).line_attr = terminal41::LineAttr::DoubleWidth;
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let layout = FrameLayout::new(&fonts, 0, false, 16);
        let anchor = renderer41::ime_cursor_rect(&fonts, 0, false, 16, (0, 2), &snap);
        let preedit = renderer41::overlay::preedit(
            &snap,
            &renderer41::PreeditState {
                text: "abc".into(),
                cursor: None,
                field: renderer41::PreeditField::Terminal,
            },
            &layout,
            &mut fonts,
        );
        assert_eq!(anchor, (32.0, 0.0, 16.0, 16.0));
        assert_eq!(
            renderer41::overlay::ime_anchor(&snap, &layout, None, &mut fonts),
            Some(anchor)
        );
        assert_eq!(
            (preedit.labels[0].x, preedit.labels[0].y),
            (anchor.0, anchor.1)
        );
    }

    #[test]
    fn last_column_wide_preedit_is_painted_beside_the_candidate_anchor() {
        let mut snap = test_snapshot(4, 1, &[0]);
        snap.input_caret = Some((0, 3));
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let layout = FrameLayout::new(&fonts, 0, false, 16);
        let state = renderer41::PreeditState {
            text: "界".into(),
            cursor: Some((3, 3)),
            field: renderer41::PreeditField::Terminal,
        };
        let mut cache = GlyphCache::new();
        let mut pixels = [0; 32 * 16];
        let anchor = overlays::OverlayPainter {
            font_system: &mut fonts,
            glyph_cache: &mut cache,
            buffer: &mut pixels,
            width: 32,
            height: 16,
        }
        .paint_terminal(&snap, &layout, Some(&state));
        assert_eq!(anchor, Some((31.0, 0.0, 1.0, 16.0)));
        assert_eq!(pixels[15 * 32 + 15], 0);
        assert_eq!(pixels[15 * 32 + 16], pack_rgb(Srgb::new(180, 180, 220)));
        assert_eq!(pixels[2 * 32 + 31], pack_rgb(Srgb::new(180, 180, 220)));
    }

    #[test]
    fn pinned_prompt_clips_image_paint_and_hit_testing_to_the_rows_below() {
        let mut term = terminal41::test_support::TestTerm::new(2, 2, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,c=2,r=2,C=1;/wAA/w==\x1b\\");
        let mut images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        images[0].name = Some("test image".into());
        let mut snap = test_snapshot(2, 2, &[0, 1]);
        let mut fonts = FontSystem::embedded(8.0, 1);
        fonts.set_cell_dimensions(8, 8).unwrap();
        for pinned in [true, false] {
            Arc::make_mut(&mut snap.rows[0]).sticky_prompt = pinned;
            let layout = FrameLayout::for_snapshot(&fonts, 0, false, 16, &snap);
            let clip = layout.terminal_image_clip(&snap, 16.0, 16.0);
            let mut pixels = [0u32; 16 * 16];
            paint_visible_images(&mut pixels, 16, 16, &images, &layout, clip);
            assert_eq!(pixels[0], if pinned { 0 } else { 0xff0000 });
            assert_eq!(pixels[8 * 16], 0xff0000);
            let mut hit = |y| {
                renderer41::overlay::image_tooltip(
                    &images,
                    (4.0, y),
                    &layout,
                    term.palette(),
                    (16.0, 16.0),
                    clip,
                    &mut fonts,
                )
                .is_some()
            };
            assert_eq!(hit(4.0), !pinned);
            assert!(hit(12.0));
        }
    }

    #[test]
    fn stationary_image_paints_its_full_compact_extent_but_not_into_the_next_block() {
        let mut term = terminal41::test_support::TestTerm::new(10, 6, 100, 16, 8);
        let paint = |term: &mut terminal41::test_support::TestTerm| {
            let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let snap = output.read();
            let images: Vec<_> = terminal41::view::visible_images(
                term.active(),
                term.viewport(),
                term.cell_height(),
                term.cell_width(),
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect();
            let layout = FrameLayout {
                cell_w: 8.0,
                cell_h: 16.0,
                baseline: 0.0,
                gutter_px: 0.0,
                tab_bar_h: 0.0,
                block_y_offset: 16.0 * terminal_block_y_offset_rows(&snap.rows, snap) as f32,
                sticky_prompt_at_top: false,
            };
            let mut pixels = vec![0; 80 * 96];
            let clip = layout.terminal_image_clip(snap, 80.0, 96.0);
            paint_visible_images(&mut pixels, 80, 96, &images, &layout, clip);
            pixels
        };

        term.process(b"old\x1b]133;A\x07>\x1b_Ga=T,f=32,s=1,v=1,r=3,C=1,q=2;/wAA/w==\x1b\\");
        let pixels = paint(&mut term);
        assert_eq!(pixels[47 * 80 + 8], 0);
        assert_eq!(pixels[48 * 80 + 8], 0xff0000);
        assert_eq!(pixels[95 * 80 + 8], 0xff0000);

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,r=20,C=1,q=2;/wAA/w==\x1b\\\r\x1b]133;A\x07next");
        let pixels = paint(&mut term);
        assert_eq!(pixels[63 * 80 + 8], 0xff0000);
        assert_eq!(pixels[64 * 80 + 8], 0);
        assert_eq!(pixels[95 * 80 + 8], 0);
    }

    #[test]
    fn physical_kitty_rows_use_the_same_fitted_pitch_as_placeholders() {
        let mut term = terminal41::test_support::TestTerm::new(5, 3, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,r=2,C=1;/wAA/w==\x1b\\\x1b[1;2H\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 50.0 / 3.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let physical = &images[0];
        let mut placeholder = physical.clone();
        placeholder.clip_cell = Some((0, 0));
        assert_eq!(layout.image_rect(physical), layout.image_rect(&placeholder));
        assert!((layout.image_rect(physical).3 - 2.0 * layout.cell_h).abs() < 0.001);
        assert_eq!(layout.image_rect(&images[1]).3, 1.0);
    }

    #[test]
    fn software_redraw_deadlines_are_calculated_from_when_the_frame_was_sampled() {
        let started = Instant::now();
        let sampled = started + Duration::from_millis(499);
        let presented = started + Duration::from_millis(501);
        let mut snap = test_snapshot(4, 3, &[0]);
        snap.cursor = Some((0, 0));
        snap.cursor_style.blink = true;
        let frame = build_startup_frame(&snap, &[], 0, sampled.duration_since(started));
        assert!(terminal_cursor(frame.snap, None, frame.cursor_blink_off).is_some());
        let deadline =
            next_startup_redraw_deadline(&frame, &snap.rows, &mut [None], started, sampled)
                .unwrap();
        assert_eq!(deadline, started + Duration::from_millis(500));
        assert!(deadline < presented);
    }

    #[test]
    fn software_redraw_deadlines_follow_cached_rows_and_dec_policy() {
        let started = Instant::now();
        let mut cache = TerminalFrameCache::default();
        let mut deadline = |snap: &TermSnapshot| {
            let frame = cache.prepare_frame(&test_frame(snap, &[], started), started);
            next_startup_redraw_deadline(
                &frame,
                cache.rows.rows(),
                &mut cache.row_blinks,
                started,
                started,
            )
        };
        let mut snap = test_snapshot(4, 3, &[0, 2]);
        snap.cursor = None;
        let policy = snap.dec_color.lookup_table;
        let top = Arc::make_mut(&mut snap.rows[0]);
        top.sticky_prompt = true;
        top.attrs[3] = CellAttrs::BLINK;
        let slow = Some(started + TEXT_BLINK_HALF_PERIOD);
        let rapid = Some(started + RAPID_TEXT_BLINK_HALF_PERIOD);
        assert_eq!(deadline(&snap), slow);
        assert_eq!(deadline(&snap), slow);
        std::sync::Arc::make_mut(&mut snap.dec_color).lookup_table =
            terminal41::DecColorLookupTable::Alternate;
        assert_eq!(deadline(&snap), None);
        let bottom = Arc::make_mut(&mut snap.rows[1]);
        bottom.generation += 1;
        bottom.attrs[0] = CellAttrs::RAPID_BLINK;
        assert_eq!(deadline(&snap), None);
        std::sync::Arc::make_mut(&mut snap.dec_color).lookup_table = policy;
        assert_eq!(deadline(&snap), rapid);
        snap.rows.pop();
        assert_eq!(deadline(&snap), slow);
        Arc::make_mut(&mut snap.rows[0]).attrs[3] = CellAttrs::RAPID_BLINK;
        assert_eq!(deadline(&snap), rapid);
        snap.viewport_cols = 3;
        assert_eq!(deadline(&snap), None);
    }

    #[test]
    fn software_redraw_deadline_ignores_blinking_cells_hidden_by_double_width() {
        let mut term = terminal41::test_support::TestTerm::new(4, 2, 10, 16, 8);
        // A rectangle fill can write past the two visible columns of a
        // double-width row.
        term.process(b"\x1b[?25l\x1b#6\x1b[6m\x1b[88;1;3;1;3$x");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let started = Instant::now();
        let elapsed = Duration::from_millis(240);
        let sampled = started + elapsed;
        let mut cache = TerminalFrameCache::default();
        let mut deadline = |snap: &TermSnapshot| {
            let frame = cache.prepare_frame(&test_frame(snap, &[], sampled), started);
            next_startup_redraw_deadline(
                &frame,
                cache.rows.rows(),
                &mut cache.row_blinks,
                started,
                sampled,
            )
        };

        let snap = output.read();
        assert_eq!(snap.rows[0].line_attr, terminal41::LineAttr::DoubleWidth);
        assert_eq!(snap.rows[0].cells[2], "X");
        assert!(snap.rows[0].attrs[2].contains(CellAttrs::RAPID_BLINK));
        assert_eq!(deadline(snap), None);

        term.process(b"\x1b[25;5m\x1b[88;1;1;1;1$x");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        assert_eq!(
            deadline(output.read()),
            Some(started + TEXT_BLINK_HALF_PERIOD)
        );

        term.process(b"\x1b[25;6m\x1b[88;1;2;1;2$x");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        assert_eq!(
            deadline(output.read()),
            Some(started + RAPID_TEXT_BLINK_HALF_PERIOD)
        );
    }

    #[test]
    fn find_keeps_the_query_suffix_and_caret_visible_when_text_is_wide() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for (cols, query, expected, caret) in [
            (12, "abcdefg", "Find: cdefg", 11),
            (12, "abcdef\u{754c}", "Find: def\u{754c}", 11),
            (12, "abcdef", "Find: bcdef", 11),
            (5, "abcdef\u{754c}", "ef\u{754c}", 4),
        ] {
            let mut snap = test_snapshot(cols, 2, &[0, 1]);
            snap.search = Some(terminal41::SearchSnapshot {
                query: query.to_owned(),
                pending: false,
                truncated: false,
                match_count: 1,
                active_idx: 0,
            });
            let overlay = renderer41::overlay::search_bar(
                &snap,
                &layout,
                cols as f32 * layout.cell_w,
                None,
                &mut fonts,
            );
            assert_eq!(overlay.labels[0].cells.concat(), expected);
            assert_eq!(overlay.rects[1].rect.0, caret as f32 * layout.cell_w);
        }
    }

    #[test]
    fn kitty_animation_paints_selected_pixels_and_stops_redraws_after_playback() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(
            concat!(
                "\x1b_Ga=T,i=7,s=1,v=1,C=1;/wAA/w==\x1b\\",
                "\x1b_Ga=f,i=7,s=1,v=1,z=1000;AAD//w==\x1b\\",
                "\x1b_Ga=a,i=7,r=1,z=1000,s=3,v=2\x1b\\",
            )
            .as_bytes(),
        );
        let now = Instant::now();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for (time, expected, animating) in [
            (now, 0xff0000, true),
            (now + Duration::from_secs(3), 0x0000ff, false),
        ] {
            let images: Vec<_> = terminal41::view::visible_images(
                term.active(),
                term.viewport(),
                term.cell_height(),
                term.cell_width(),
                term.kitty_images(),
                term.palette(),
                time,
            )
            .collect();
            let snap = test_snapshot(80, 24, &[]);
            let frame = build_startup_frame(&snap, &images, 0, Duration::ZERO);
            let mut buffer = [0u32; 1];
            let clip = layout.terminal_image_clip(frame.snap, 1.0, 1.0);
            paint_visible_images(&mut buffer, 1, 1, frame.visible_images, &layout, clip);
            assert_eq!(buffer[0], expected);
            assert_eq!(
                next_startup_redraw_deadline(&frame, &snap.rows, &mut [], now, now).is_some(),
                animating
            );
        }
    }

    #[test]
    fn kitty_placeholder_draws_only_its_piece_inside_its_cell() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(
            concat!(
                "\x1b_Ga=T,i=42,f=32,s=2,v=1,U=1,c=4,r=1;/wAA/wAA//8=\x1b\\",
                "\x1b[38;5;42m\u{10EEEE}\u{0305}\u{030E}\x1b[39m",
            )
            .as_bytes(),
        );
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        let mut buffer = [0u32; 16 * 32];
        let clip = layout.terminal_image_clip(&test_snapshot(2, 2, &[]), 16.0, 32.0);
        paint_visible_images(&mut buffer, 16, 32, &images, &layout, clip);
        assert_eq!(buffer[7], 0x0800f7);
        assert_eq!(buffer[8], 0);
        assert_eq!(buffer[16 * 16], 0);
    }

    #[test]
    fn deep_kitty_images_change_blending_only_within_their_clipped_coverage() {
        let mut term = terminal41::test_support::TestTerm::new(2, 1, 0, 8, 8);
        term.process(
            b"\x1b]11;#ff0000\x07\
              \x1b]21;transparent_background_color1=blue@0.5\x07\
              \x1b_Ga=T,i=42,f=32,s=1,v=1,c=1,r=1,C=1,z=-1073741825;AP8A/w==\x1b\\\
              \x1b[H\x1b[48;2;0;0;255m ",
        );
        let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = snapshots.output_buffer().as_ref().clone();
        snap.cursor = None;
        let image = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .next()
        .expect("deep Kitty image");
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 8).unwrap();
        for (screen_col, x_offset, y_offset, image_height) in
            [(0, 0, 0, 8), (1, 0, 0, 8), (0, 4, 2, 4), (2, 0, 0, 8)]
        {
            let mut image = image.clone();
            image.screen_col = screen_col;
            image.cell_fit = None;
            image.cell_x_offset = x_offset;
            image.cell_y_offset = y_offset;
            image.display_width = 8;
            image.display_height = image_height;
            let images = [image.clone(), image];
            let frame = build_startup_frame(&snap, &images, 0, Duration::ZERO);
            let mut pixels = [0; 16 * 8];
            paint_frame(
                &mut pixels,
                winit::dpi::PhysicalSize::new(16, 8),
                &mut fonts,
                &mut GlyphCache::new(),
                &mut TerminalPaintCache::default(),
                &snap.rows,
                frame,
                TerminalFrameMode::Live,
                Instant::now(),
                false,
                None,
                None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            let left = screen_col as usize * 8 + x_offset as usize;
            let top = y_offset as usize;
            for (y, scanline) in pixels.as_chunks::<16>().0.iter().enumerate() {
                for (x, &pixel) in scanline.iter().enumerate() {
                    let covered = (left..left + 8).contains(&x)
                        && (top..top + image_height as usize).contains(&y);
                    let expected = match (x < 8, covered) {
                        (true, true) => 0x007f80,
                        (true, false) => 0x000080,
                        (false, true) => 0x00ff00,
                        (false, false) => 0xff0000,
                    };
                    assert_eq!(
                        pixel, expected,
                        "image at ({left}, {top}), pixel ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn images_layer_around_explicit_backgrounds_and_text() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(4, 1, &[0]);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.bg[1..].fill(Srgb::new(0, 0, 255));
        row.bg_source[1..].fill(terminal41::ColorSource::Direct);
        row.cells[2..].fill("H".into());
        let image = |z_index, screen_col: u32, display_width, pixel: [u8; 4]| VisibleImage {
            name: None,
            source_rect: None,
            image: image41::DecodedImage::single_frame(1, 1, pixel.to_vec()),
            id: u64::from(screen_col),
            placement_order: u64::from(screen_col),
            kitty_image_id: Some(screen_col + 1),
            kitty_pixel_revision: Some(1),
            screen_row: 0,
            screen_col: screen_col as i32,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width,
            display_height: 16,
            frame_index: 0,
            next_frame_in: None,
            z_index,
        };
        let images = vec![
            image(1, 3, 8, [255, 0, 255, 128]),
            image(-1_073_741_824, 2, 16, [0, 255, 0, 255]),
            image(-1_073_741_825, 0, 32, [255, 0, 0, 255]),
            image(0, 3, 8, [0, 255, 0, 255]),
        ];
        let frame = build_startup_frame(&snap, &images, 0, Duration::ZERO);
        let mut pixels = [0; 32 * 16];
        paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(32, 16),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            frame,
            TerminalFrameMode::Live,
            Instant::now(),
            false,
            None,
            None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );

        let mut middle_cell = Vec::new();
        for row in pixels.as_chunks::<32>().0 {
            assert_eq!(row[..8], [0xff0000; 8]);
            assert_eq!(row[8..16], [0x0000ff; 8]);
            middle_cell.extend_from_slice(&row[16..24]);
            assert_eq!(row[24..], [0x807f80; 8]);
        }
        assert!(middle_cell.contains(&0x00ff00));
        assert!(middle_cell.iter().any(|&pixel| pixel != 0x00ff00));
    }

    #[test]
    fn cursor_blink_reuses_filtered_image_pixels_and_blends_over_the_new_cursor() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(1, 1, &[0]);
        snap.cursor = Some((0, 0));
        snap.cursor_style.blink = true;
        snap.cursor_style.shape = config41::CursorShape::Block;
        let image = VisibleImage {
            name: None,
            source_rect: None,
            image: image41::DecodedImage::single_frame(
                32,
                1,
                [255, 0, 0, 255, 0, 255, 0, 0].repeat(16),
            ),
            id: 1,
            placement_order: 1,
            kitty_image_id: Some(1),
            kitty_pixel_revision: Some(1),
            screen_row: 0,
            screen_col: 0,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width: 8,
            display_height: 16,
            frame_index: 0,
            next_frame_in: None,
            z_index: 1,
        };
        let started = Instant::now();
        let mut glyphs = GlyphCache::new();
        let mut render = |terminal: &mut TerminalFrameCache, elapsed| {
            let frame = terminal.prepare_frame(
                &test_frame(&snap, std::slice::from_ref(&image), started + elapsed),
                started,
            );
            let mut pixels = [0; 8 * 16];
            paint_frame(
                &mut pixels,
                winit::dpi::PhysicalSize::new(8, 16),
                &mut fonts,
                &mut glyphs,
                &mut terminal.paint,
                terminal.rows.rows(),
                frame,
                TerminalFrameMode::Live,
                started,
                false,
                None,
                None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            pixels
        };
        let mut terminal = TerminalFrameCache::default();
        let cursor_on = render(&mut terminal, Duration::ZERO);
        images::MIXED_SOURCE_READS.with(|reads| reads.set(0));
        let blink = renderer41::frame_state::CURSOR_BLINK_HALF_PERIOD;
        let cached_cursor_off = render(&mut terminal, blink);
        assert_eq!(images::MIXED_SOURCE_READS.with(|reads| reads.get()), 0);
        let fresh_cursor_off = render(&mut TerminalFrameCache::default(), blink);
        assert!(images::MIXED_SOURCE_READS.with(|reads| reads.get()) > 0);
        assert_eq!(cached_cursor_off, fresh_cursor_off);
        assert_ne!(cursor_on, fresh_cursor_off);
    }

    #[test]
    fn hidden_working_tabs_do_not_schedule_spark_redraws() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(12, 2, &[0, 1]);
        snap.cursor = None;
        let activity = terminal41::TabActivity {
            state: terminal41::ActivityState::Working,
            progress: None,
            detail: None,
        };
        let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
            label: "Build",
            active: true,
            activity: Some(&activity),
            drag_left: None,
        })];
        let mut glyph_cache = GlyphCache::new();
        let app_started = Instant::now();
        for (width, height, expect_redraw) in [
            (96, 56, false),
            (97, 56, true),
            (97, 4, false),
            (96, 56, false),
        ] {
            let size = winit::dpi::PhysicalSize::new(width, height);
            let mut pixels = vec![0; (size.width * size.height) as usize];
            let frame = paint_frame(
                &mut pixels,
                size,
                &mut fonts,
                &mut glyph_cache,
                &mut TerminalPaintCache::default(),
                &snap.rows,
                build_startup_frame(&snap, &[], 0, Duration::ZERO),
                TerminalFrameMode::Live,
                app_started,
                false,
                None,
                None,
                &Overlays::default().resolve(),
                StartupChrome {
                    frame: FrameChrome {
                        tabs: &tabs,
                        ..FrameChrome::default()
                    },
                    ..StartupChrome::default()
                },
            );
            assert_eq!(
                frame.next_redraw.is_some(),
                expect_redraw,
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn cell_graphics_keep_their_nominal_height_when_the_surface_clips_the_row() {
        const WIDTH: usize = 16;
        let mut term = terminal41::test_support::TestTerm::new(2, 1, 0, 16, 8);
        term.process("\x1b[?25l\x1b[38;2;255;0;0;48;2;0;0;255m\u{2584}\u{2580}".as_bytes());
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.output_buffer();
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut glyph_cache = GlyphCache::new();

        for height in [16, 8] {
            let mut pixels = vec![0; WIDTH * height];
            paint_frame(
                &mut pixels,
                winit::dpi::PhysicalSize::new(WIDTH as u32, height as u32),
                &mut fonts,
                &mut glyph_cache,
                &mut TerminalPaintCache::default(),
                &snap.rows,
                build_startup_frame(snap, &[], 0, Duration::ZERO),
                TerminalFrameMode::Live,
                Instant::now(),
                false,
                None,
                None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );

            for (y, scanline) in pixels.as_chunks::<WIDTH>().0.iter().enumerate() {
                let (lower_block, upper_block) = if y < 8 {
                    (0x0000ff, 0xff0000)
                } else {
                    (0xff0000, 0x0000ff)
                };
                assert_eq!(scanline[..8], [lower_block; 8], "height {height}, y {y}");
                assert_eq!(scanline[8..], [upper_block; 8], "height {height}, y {y}");
            }
        }
    }

    #[test]
    fn fractional_row_backgrounds_cover_the_terminal_and_gutter() {
        const WIDTH: usize = 80;
        const HEIGHT: usize = 881;
        const TAB_HEIGHT: usize = 30;
        const ROWS: u32 = 42;

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 20).unwrap();
        let mut snap = test_snapshot(8, ROWS, &(0..ROWS).collect::<Vec<_>>());
        snap.cursor = None;
        let background = Srgb::new(255, 0, 0);
        for row in &mut snap.rows {
            let row = Arc::make_mut(row);
            row.bg.fill(background);
            row.bg_source.fill(terminal41::ColorSource::Direct);
        }

        let mut pixels = vec![0; WIDTH * HEIGHT];
        paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            None,
            &Overlays::default().resolve(),
            StartupChrome {
                frame: FrameChrome {
                    tabs: &[TabBarEntry::DropSlot],
                    ..FrameChrome::default()
                },
                ..StartupChrome::default()
            },
        );

        let expected = pack_rgb(background);
        for (y, scanline) in pixels
            .as_chunks::<WIDTH>()
            .0
            .iter()
            .enumerate()
            .skip(TAB_HEIGHT)
        {
            assert_eq!(scanline, &[expected; WIDTH], "scanline {y}");
        }
    }

    #[test]
    fn alternate_screen_reverse_video_starts_at_the_window_edge() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(8, 2, &[0, 1]);
        snap.on_alt_screen = true;
        snap.cursor = None;
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::REVERSE;
        row.fg[0] = Srgb::new(255, 0, 0);
        row.fg_source[0] = terminal41::ColorSource::Direct;
        let blocks = Arc::make_mut(&mut snap.rows[1]);
        blocks.cells.fill("\u{2588}".into());
        blocks.fg.fill(Srgb::new(0, 255, 0));
        blocks.fg_source.fill(terminal41::ColorSource::Direct);

        // Eight columns share the 12 gutter pixels, giving a pitch of 9.5.
        let mut pixels = vec![0; 76 * 32];
        paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(76, 32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        for line in pixels[..76 * 16].as_chunks::<76>().0 {
            assert_eq!(line[..9], [0xff0000; 9]);
            assert_eq!(line[9..], [0; 67]);
        }
        assert!(pixels[76 * 16..].iter().all(|&pixel| pixel == 0x00ff00));
    }

    #[test]
    fn fractional_row_cell_graphics_and_gutter_use_pixel_center_coverage() {
        const WIDTH: usize = 28;
        const HEIGHT: usize = 396;
        const ROWS: u32 = 24;

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(2, ROWS, &(0..ROWS).collect::<Vec<_>>());
        snap.cursor = None;
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);
        let row = Arc::make_mut(&mut snap.rows[1]);
        row.prompt_start = true;
        row.exit_status = Some(0);
        row.cells[0] = "\u{2580}".into();
        row.cells[1] = "\u{2584}".into();
        row.fg.fill(Srgb::new(255, 0, 0));
        row.fg_source.fill(terminal41::ColorSource::Direct);

        let mut pixels = vec![0; WIDTH * HEIGHT];
        let painted = paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        assert_eq!(painted.gutter_px, 12.0);
        for (y, scanline) in pixels.as_chunks::<WIDTH>().0.iter().enumerate() {
            let upper_block = if (16..24).contains(&y) { 0xff0000 } else { 0 };
            let lower_block = if (24..33).contains(&y) { 0xff0000 } else { 0 };
            assert_eq!(scanline[12..20], [upper_block; 8], "upper block at {y}");
            assert_eq!(scanline[20..28], [lower_block; 8], "lower block at {y}");
        }
        let scanline = &pixels[20 * WIDTH..21 * WIDTH];
        assert_eq!(
            scanline[..12],
            [
                0, 0, 0x50c878, 0x50c878, 0x50c878, 0x50c878, 0x50c878, 0x50c878, 0x50c878,
                0x50c878, 0, 0
            ],
        );
    }

    #[test]
    fn italic_and_osc66_cell_graphics_tile_at_fractional_pitch() {
        const WIDTH: usize = 140;
        const HEIGHT: usize = 134; // 8 rows at 16.75 pixels.

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut term = terminal41::test_support::TestTerm::new(16, 8, 0, 16, 8);
        term.process(
            concat!(
                "\x1b[?25l\x1b[38;2;255;255;255m \u{2588} \u{2500}\u{2500}   ",
                "\x1b[3m \u{2588} \u{2500}\u{2500}\x1b[23m",
                "\x1b[2;1H\x1b]66;w=2:s=4;\u{2588}\u{2588}\x07",
                "\x1b]66;w=1:s=4;\u{2588}\x07",
                "\x1b]66;w=1:s=4:n=1:d=2:h=1:v=1;\u{2588}\x07",
                "\x1b[8;1H ", // Keep the viewport from bottom-aligning sparse rows.
            )
            .as_bytes(),
        );
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = snapshots.read().as_ref().clone();
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);

        let mut pixels = vec![0; WIDTH * HEIGHT];
        let painted = paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        assert_eq!(painted.gutter_px, 12.0);
        let scanlines = pixels.as_chunks::<WIDTH>().0;
        assert!(
            scanlines[..17]
                .iter()
                .any(|line| line[36..52] == [0xffffff; 16])
        );
        for (y, line) in scanlines.iter().enumerate() {
            if y < 17 {
                assert_eq!(line[20..28], [0xffffff; 8], "full block at {y}");
                assert_eq!(line[12..76], line[76..140], "italic graphics at {y}");
            } else {
                let full = if y < 84 { 0xffffff } else { 0 };
                let aligned = if (50..84).contains(&y) { 0xffffff } else { 0 };
                assert_eq!(line[12..108], [full; 96], "adjoining blocks at {y}");
                assert_eq!(line[108..124], [0; 16], "alignment padding at {y}");
                assert_eq!(line[124..140], [aligned; 16], "aligned block at {y}");
            }
        }
    }

    #[test]
    fn full_block_glyphs_cover_every_scanline_at_fractional_row_pitch() {
        const WIDTH: usize = 16;
        const HEIGHT: usize = 610;
        const TAB_HEIGHT: usize = 24;
        const ROWS: u32 = 36;

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(2, ROWS, &(0..ROWS).collect::<Vec<_>>());
        snap.cursor = None;
        for row in &mut snap.rows {
            let row = Arc::make_mut(row);
            row.cells.fill("\u{2588}".into());
            row.fg.fill(Srgb::new(255, 0, 0));
            row.fg_source.fill(terminal41::ColorSource::Direct);
        }

        let mut pixels = vec![0; WIDTH * HEIGHT];
        paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            false,
            None,
            None,
            &Overlays::default().resolve(),
            StartupChrome {
                frame: FrameChrome {
                    tabs: &[TabBarEntry::DropSlot],
                    ..FrameChrome::default()
                },
                ..StartupChrome::default()
            },
        );

        for (y, scanline) in pixels
            .as_chunks::<WIDTH>()
            .0
            .iter()
            .enumerate()
            .skip(TAB_HEIGHT)
        {
            assert_eq!(scanline, &[0xff0000; WIDTH], "scanline {y}");
        }
    }

    #[test]
    fn find_paints_below_the_last_match_and_status_row() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let (width, height) = (80, 50);
        let mut snap = test_snapshot(10, 2, &[0, 1, 2]);
        snap.total_rows = 3;
        snap.status_line_row = Some(2);
        snap.search_active = true;
        snap.search = Some(terminal41::SearchSnapshot {
            query: "z".into(),
            pending: false,
            truncated: false,
            active_idx: 0,
            match_count: 1,
        });
        snap.cursor = None;
        let last_row = Arc::make_mut(&mut snap.rows[1]);
        last_row.cells[0] = "z".into();
        last_row.matched[0] = true;
        last_row.active_match[0] = true;
        last_row.fg[0] = Srgb::new(200, 200, 200);
        last_row.bg[0] = Srgb::new(0, 0, 0);
        last_row.fg_source[0] = terminal41::ColorSource::Direct;
        last_row.bg_source[0] = terminal41::ColorSource::Direct;
        let status_fg = snap.palette.status_line_fg();
        let overlays = Overlays {
            preedit: Some(renderer41::PreeditState {
                text: "あ".into(),
                cursor: Some((0, 0)),
                field: renderer41::PreeditField::Find,
            }),
            ..Default::default()
        };
        let frame = build_startup_frame(&snap, &[], 0, Duration::ZERO);
        let mut pixels = vec![0; width * height];
        paint_frame(
            &mut pixels,
            winit::dpi::PhysicalSize::new(width as u32, height as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            frame,
            TerminalFrameMode::Live,
            Instant::now(),
            false,
            None,
            None,
            &overlays.resolve(),
            StartupChrome::default(),
        );

        assert_eq!(pixels[20 * width], 0x646464);
        assert_eq!(pixels[36 * width], pack_rgb(status_fg));
        assert_eq!(
            pixels[42 * width + width - 1],
            pack_rgb(Srgb::new(24, 24, 32))
        );
        assert!(
            pixels[49 * width + 7 * 8..49 * width + 9 * 8]
                .contains(&pack_rgb(Srgb::new(180, 180, 220)))
        );
    }

    #[test]
    fn large_status_line_marker_stays_in_its_gutter_and_reverses_with_the_border() {
        let mut fonts = FontSystem::embedded(48.0, 1);
        let gutter = compute_gutter_width(fonts.cell_width()) as usize;
        assert_eq!(gutter, 12);
        let glyph = status_line_marker_glyph(&mut fonts).unwrap();
        let raster = GlyphRasterRequest::unscaled(&glyph, [255; 3]).rasterize(&fonts);
        assert!(raster.width as usize > gutter);

        let width = gutter + 4 * fonts.cell_width() as usize;
        let cell_h = fonts.cell_height() as usize;
        let height = 2 * cell_h;
        let mut snap = test_snapshot(4, 1, &[0]);
        snap.total_rows = 2;
        snap.status_line_row = Some(1);
        snap.cursor = None;
        let fg = Srgb::new(240, 240, 240);
        let bg = Srgb::new(32, 32, 32);
        std::sync::Arc::make_mut(&mut snap.palette).status_line_fg_override = Some(fg);
        std::sync::Arc::make_mut(&mut snap.palette).status_line_bg_override = Some(bg);
        snap.rows
            .push(renderer41::paint::local_status_line_row("", 4, 1, 2, &snap.palette).into());

        for (reverse, border, backing) in [(false, fg, bg), (true, bg, fg)] {
            snap.screen_reverse = reverse;
            let mut pixels = vec![0; width * height];
            paint_frame(
                &mut pixels,
                winit::dpi::PhysicalSize::new(width as u32, height as u32),
                &mut fonts,
                &mut GlyphCache::new(),
                &mut TerminalPaintCache::default(),
                &snap.rows,
                build_startup_frame(&snap, &[], 0, Duration::ZERO),
                TerminalFrameMode::Live,
                Instant::now(),
                true,
                None,
                None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );

            let border_px = renderer41::layout::status_border_thickness(cell_h as f32) as usize;
            assert_eq!(pixels[cell_h * width + gutter], pack_rgb(border));
            let inside = &pixels[(cell_h + border_px) * width..(height - border_px) * width];
            assert!(inside.chunks_exact(width).any(|row| {
                row[border_px..gutter]
                    .iter()
                    .any(|&pixel| pixel != pack_rgb(backing))
            }));
            assert!(inside.chunks_exact(width).all(|row| {
                row[gutter..width - border_px]
                    .iter()
                    .all(|&pixel| pixel == pack_rgb(backing))
            }));
        }
    }

    #[test]
    fn status_line_cache_padding_does_not_move_prompt_to_top() {
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 4, &[0, 4]);
        snap.total_rows = 5;
        snap.status_line_row = Some(4);
        snap.cursor = Some((0, 0));
        let now = Instant::now();
        let frame = cache.prepare_frame(&test_frame(&snap, &[], now), now);

        assert!(std::ptr::eq(frame.snap, &snap));
        assert_eq!(frame.snap.rows.len(), 2);
        assert_eq!(cache.rows.rows().len(), 5);
        assert_eq!(frame.block_y_offset_rows, 3);
    }

    #[test]
    fn repainting_the_same_resize_snapshot_keeps_cached_blank_rows() {
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 4, &[0, 4]);
        snap.total_rows = 5;
        snap.status_line_row = Some(4);
        snap.reset_cached_rows = true;
        let now = Instant::now();
        let frame = test_frame(&snap, &[], now);
        cache.prepare_frame(&frame, now);
        let first = cache.rows.rows()[2].clone();
        cache.prepare_frame(&frame, now);
        assert!(Arc::ptr_eq(&first, &cache.rows.rows()[2]));
    }

    #[test]
    fn software_frames_reuse_highlighted_rows_until_selection_clears() {
        use terminal41::selection::CapturedSelection;
        use terminal41::selection::SelectionMode;
        use terminal41::test_support::TestTerm;

        let now = Instant::now();
        let mut term = TestTerm::new(8, 3, 0, 16, 8);
        term.process(b"selected\r\nother");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read().clone();
        let capture = CapturedSelection::start(snap.clone(), 0, 0, SelectionMode::Char).unwrap();
        let selection = Arc::new(capture.extend(snap.clone(), 0, 2, false).unwrap());
        let mut cache = TerminalFrameCache::default();
        let mut prepare = |selection| {
            cache.prepare_frame(
                &TerminalFrame {
                    selection,
                    ..test_frame(&snap, &[], now)
                },
                now,
            );
            cache.rows.rows().to_vec()
        };
        let selected = prepare(Some(&selection));
        let unchanged = prepare(Some(&selection));
        assert_eq!(&selected[0].selected[..4], &[true, true, true, false]);
        assert!(Arc::ptr_eq(&selected[0], &unchanged[0]));
        let cleared = prepare(None);
        assert!(Arc::ptr_eq(&cleared[0], &snap.rows[0]));
        assert!(Arc::ptr_eq(&cleared[1], &selected[1]));
    }

    #[test]
    fn borrowed_frame_paints_captured_selection_without_changing_snapshot() {
        use terminal41::selection::CapturedSelection;
        use terminal41::selection::SelectionMode;

        let now = Instant::now();
        let fonts = FontSystem::embedded(16.0, 1);
        let size = winit::dpi::PhysicalSize::new(8 * fonts.cell_width(), 3 * fonts.cell_height());
        let mut term = terminal41::test_support::TestTerm::new(
            8,
            3,
            0,
            fonts.cell_height(),
            fonts.cell_width(),
        );
        term.process(b"\x1b[?25lselect\r\nother");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read().clone();
        let capture = CapturedSelection::start(snap.clone(), 0, 0, SelectionMode::Char).unwrap();
        let selection = Arc::new(capture.extend(snap.clone(), 0, 2, false).unwrap());
        let mut painter = Painter::terminal(fonts, now);
        let mut draw = |selection| {
            let mut pixels = vec![0; (size.width * size.height) as usize];
            painter.draw(
                &mut pixels,
                size,
                TerminalFrame {
                    selection,
                    ..test_frame(&snap, &[], now)
                },
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            pixels
        };
        let before = draw(None);
        assert_ne!(draw(Some(&selection)), before);
        assert_eq!(draw(None), before);
        assert!(snap.rows[0].selected.iter().all(|selected| !selected));
    }

    #[test]
    fn painting_uses_the_host_scene_even_when_its_rows_have_the_same_generation() {
        let started = Instant::now();
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 3, &[0, 1, 2]);
        snap.input_caret = Some((1, 0));
        snap.cursor = snap.input_caret;
        Arc::make_mut(&mut snap.rows[1]).cells[0] = SmolStr::new_inline("A");
        let first = cache.prepare_frame(&test_frame(&snap, &[], started), started);
        assert_eq!(cache.rows.rows()[1].cells[0], "A");

        let mut held = snap.clone();
        Arc::make_mut(&mut held.rows[1]).cells[0] = SmolStr::new_inline("B");
        let frozen = cache.prepare_frame(
            &TerminalFrame {
                mode: TerminalFrameMode::Frozen { refresh_rows: true },
                ..test_frame(&held, &[], started)
            },
            started,
        );
        assert_eq!(cache.rows.rows()[1].cells[0], "B");
        assert_eq!(frozen.snap.input_caret, Some((1, 0)));
        assert_eq!(frozen.blink_off, first.blink_off);

        let mut incoming = held.clone();
        Arc::make_mut(&mut incoming.rows[1]).cells[0] = SmolStr::new_inline("C");
        incoming.input_caret = Some((1, 1));
        let resumed = cache.prepare_frame(
            &test_frame(&incoming, &[], started + TEXT_BLINK_HALF_PERIOD),
            started,
        );
        assert_eq!(cache.rows.rows()[1].cells[0], "C");
        assert_eq!(resumed.snap.input_caret, Some((1, 1)));
        assert_ne!(resumed.blink_off, first.blink_off);

        let mut fonts = FontSystem::embedded(16.0, 1);
        let height = fonts.cell_height() * 3;
        let layout = FrameLayout::new(&fonts, 0, false, height);
        let positions = [&first, &frozen, &resumed].map(|frame| {
            let snap = frame.snap;
            let anchor = renderer41::overlay::ime_anchor(snap, &layout, None, &mut fonts).unwrap();
            let preedit = renderer41::overlay::preedit(
                snap,
                &renderer41::PreeditState {
                    text: "abc".into(),
                    cursor: None,
                    field: renderer41::PreeditField::Terminal,
                },
                &layout,
                &mut fonts,
            );
            assert_eq!(
                (preedit.labels[0].x, preedit.labels[0].y),
                (anchor.0, anchor.1)
            );
            (anchor.0, anchor.1)
        });
        assert_eq!(positions[0], positions[1]);
        assert_eq!(positions[2].0, positions[0].0 + fonts.cell_width() as f32);
    }

    pub(super) fn test_snapshot(
        cols: u32,
        rows: u32,
        row_indices: &[u32],
    ) -> TermSnapshot {
        let mut snap = terminal41::test_support::empty_snapshot(cols, rows);
        snap.rows = row_indices
            .iter()
            .copied()
            .map(|row| test_row(row, cols, &snap.palette).into())
            .collect();
        snap
    }

    fn test_row(
        screen_row: u32,
        cols: u32,
        palette: &ColorPalette,
    ) -> RowSnapshot {
        let mut row = renderer41::row_cache::blank_row(screen_row, cols, palette);
        row.generation = screen_row as u64 + 1;
        row
    }
}

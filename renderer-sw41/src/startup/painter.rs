use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::Overlays;
use renderer41::ResolvedOverlays;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::compute_gutter_width;
use renderer41::frame_overlay::FrameOverlayScene;
use renderer41::frame_overlay::OverlayLayer;
use renderer41::frame_overlay::OverlayPass;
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
use renderer41::layout::terminal_block_y_offset_rows;
use renderer41::overlay::CompletionPaint;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::row_blink_attrs;
use renderer41::row_cache::RowChanges;
use renderer41::row_cache::SnapshotRows;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;
use view41::ViewId;

use super::alpha::SurfaceAlpha;
use super::chrome::paint_gutter_markers;
use super::chrome::paint_status_line_chrome;
use super::glyph_cache::GlyphCache;
use super::images::ImageCache;
use super::images::{
    self,
};
use super::overlays::OverlayPainter;
#[cfg(feature = "window")]
use super::presenter::startup_grid_dimensions;
use super::raster::fill_rect_rgba;
use super::raster::rect_i32;
use super::rows::RowPaint;
use super::rows::{
    self,
};
use super::shaped_rows::ShapedRows;
use super::tab_bar::paint_planned_tab_tooltip;
use super::tab_bar::paint_tab_bar_layer;
use super::wallpaper::CachedBackground;
use super::wallpaper::paint_background;

/// Persistent shaping, glyph and image caches for terminal rendering.
pub struct Painter {
    pub(super) font_system: FontSystem,
    pub(super) app_started: Instant,
    pub(super) glyph_cache: GlyphCache,
    pub(super) drcs_glyphs: Option<font41::DrcsGlyphMap>,
    pub(super) gutter_enabled: bool,
    pub(super) surface_alpha: SurfaceAlpha,
    pub(super) background: Option<CachedBackground>,
    #[cfg(feature = "window")]
    font_state: Arc<()>,
    pub(super) bell_started: Option<Instant>,
    pub(super) terminal: TerminalFrameCache,
    pub(super) pane_caches: HashMap<view41::ViewId, TerminalFrameCache>,
    pub(super) pane_scratch: Vec<u32>,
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

    pub(super) fn new(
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
            surface_alpha: SurfaceAlpha::Opaque,
            background: None,
            #[cfg(feature = "window")]
            font_state: Arc::default(),
            bell_started: None,
            terminal: TerminalFrameCache::default(),
            pane_caches: HashMap::new(),
            pane_scratch: Vec::new(),
        }
    }

    pub fn fonts(&self) -> &FontSystem {
        &self.font_system
    }

    pub fn fonts_mut(&mut self) -> &mut FontSystem {
        &mut self.font_system
    }

    pub fn gutter_enabled(&self) -> bool {
        self.gutter_enabled
    }

    pub fn replace_fonts(
        &mut self,
        fonts: FontSystem,
    ) {
        self.font_system = fonts;
        #[cfg(feature = "window")]
        {
            self.font_state = Arc::default();
        }
        self.glyph_cache.clear();
        self.invalidate();
    }

    /// Call after a failed presentation or a change of terminal identity.
    pub fn invalidate(&mut self) {
        self.terminal = TerminalFrameCache::default();
        self.pane_caches.clear();
    }

    pub fn bell(
        &mut self,
        now: Instant,
    ) {
        self.bell_started = Some(now)
    }

    /// Set the window background opacity in `[0.0, 1.0]`. Values below `1.0`
    /// switch frame output from opaque `0x00RRGGBB` to premultiplied
    /// `0xAARRGGBB`.
    pub fn set_opacity(
        &mut self,
        opacity: f32,
    ) {
        self.surface_alpha = SurfaceAlpha::from_opacity(opacity);
    }

    pub fn is_translucent(&self) -> bool {
        self.surface_alpha.is_translucent()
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
            (width, height),
            TerminalFrame {
                view_id: ViewId(0),
                snapshot: &snap,
                images: &images,
                mode: TerminalFrameMode::Live,
                blink_sampled_at: now,
                selection: None,
                hovered_link: None,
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

    pub(super) fn draw(
        &mut self,
        buffer: &mut [u32],
        size: (u32, u32),
        terminal: TerminalFrame<'_>,
        overlays: &ResolvedOverlays<'_>,
        chrome: StartupChrome<'_>,
    ) -> PaintedFrame {
        self.pane_caches.clear();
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
        let mut painted = paint_frame_with_alpha(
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
            self.surface_alpha,
            self.background.as_mut(),
            &mut self.bell_started,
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
#[cfg(feature = "window")]
impl Painter {
    pub fn sync_loaded_fonts(&mut self) -> bool {
        let generation = self.font_system.font_generation();
        let changed = self.font_system.sync_loaded_fonts();
        if changed {
            self.font_state = Arc::default();
        }
        if generation != self.font_system.font_generation() {
            self.glyph_cache.clear();
        }
        changed
    }

    /// Compare with `Arc::ptr_eq` to detect installed font changes, including
    /// fallback updates that preserve cell dimensions and glyph rasters.
    pub fn font_state(&self) -> &Arc<()> {
        &self.font_state
    }

    /// Grid size after reserving space for the gutter and the tab bar.
    pub fn grid_dimensions(
        &self,
        size: winit::dpi::PhysicalSize<u32>,
    ) -> (u32, u32) {
        startup_grid_dimensions(&self.font_system, self.gutter_enabled, size)
    }

    pub fn set_layout(
        &mut self,
        fonts: FontSystem,
        gutter: bool,
    ) {
        self.replace_fonts(fonts);
        self.gutter_enabled = gutter;
    }

    pub(super) fn paint_background(
        &mut self,
        buffer: &mut [u32],
        width: usize,
        height: usize,
        backing: palette::Srgb<u8>,
        now: Instant,
    ) -> (bool, Option<Instant>) {
        self.pane_caches.clear();
        let backing = self
            .surface_alpha
            .pack_premultiplied(backing, self.surface_alpha.bg_alpha());
        paint_background(
            self.background.as_mut(),
            buffer,
            width,
            height,
            backing,
            self.surface_alpha,
            now,
        )
    }
}

pub(super) struct StartupFrame<'a> {
    pub(super) snap: &'a TermSnapshot,
    pub(super) visible_images: &'a [VisibleImage],
    pub(super) block_y_offset_rows: u32,
    pub(super) cursor_blink_off: bool,
    pub(super) blink_off: bool,
    pub(super) rapid_blink_off: bool,
}

#[derive(Default)]
pub(super) struct TerminalFrameCache {
    pub(super) frozen: bool,
    pub(super) rows: SnapshotRows,
    pub(super) row_blinks: Vec<Option<CellAttrs>>,
    pub(super) drcs_glyphs: Option<font41::DrcsGlyphMap>,
    pub(super) paint: TerminalPaintCache,
}

#[derive(Default)]
pub(super) struct TerminalPaintCache {
    pub(super) shaped: ShapedRows,
    pub(super) images: ImageCache,
}

pub(super) struct PaintedFrame {
    pub(super) ime_anchor: Option<renderer41::overlay::ImeAnchor>,
    #[cfg(feature = "window")]
    pub(super) consent_geometry: renderer41::card::ConsentGeometry,
    #[cfg(any(feature = "window", test))]
    pub(super) gutter_px: f32,
    #[cfg(any(feature = "window", test))]
    pub(super) dialog_painted: bool,
    pub(super) next_redraw: Option<Instant>,
}

#[derive(Default)]
pub(super) struct StartupChrome<'a> {
    // A retained terminal scene freezes blink, but the window's tabs and
    // bell must keep advancing. Embedders can supply their own frame clock.
    pub(super) sampled_at: Option<Instant>,
    pub(super) frame: FrameChrome<'a>,
}

#[cfg(test)]
pub(super) fn paint_frame(
    buffer: &mut [u32],
    size: (u32, u32),
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    terminal: &mut TerminalPaintCache,
    rows: &[Arc<RowSnapshot>],
    frame: StartupFrame<'_>,
    mode: TerminalFrameMode,
    app_started: Instant,
    gutter_enabled: bool,
    background: Option<&mut CachedBackground>,
    bell_started: &mut Option<Instant>,
    overlays: &ResolvedOverlays<'_>,
    chrome: StartupChrome<'_>,
) -> PaintedFrame {
    paint_frame_with_alpha(
        buffer,
        size,
        font_system,
        glyph_cache,
        terminal,
        rows,
        frame,
        mode,
        app_started,
        gutter_enabled,
        SurfaceAlpha::Opaque,
        background,
        bell_started,
        overlays,
        chrome,
    )
}

pub(super) fn paint_frame_with_alpha(
    buffer: &mut [u32],
    size: (u32, u32),
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    terminal: &mut TerminalPaintCache,
    rows: &[Arc<RowSnapshot>],
    frame: StartupFrame<'_>,
    mode: TerminalFrameMode,
    app_started: Instant,
    gutter_enabled: bool,
    surface_alpha: SurfaceAlpha,
    background: Option<&mut CachedBackground>,
    bell_started: &mut Option<Instant>,
    overlays: &ResolvedOverlays<'_>,
    chrome: StartupChrome<'_>,
) -> PaintedFrame {
    let StartupChrome {
        sampled_at,
        frame: chrome,
    } = chrome;
    let gutter = if gutter_enabled {
        compute_gutter_width(font_system.cell_width())
    } else {
        0
    };
    let snap = frame.snap;
    let mut layout =
        FrameLayout::for_snapshot(font_system, gutter, !chrome.tabs.is_empty(), size.1, snap);
    layout.block_y_offset = frame.block_y_offset_rows as f32 * layout.cell_h;
    let mut ordered_images: Vec<_> = frame.visible_images.iter().collect();
    let images = order_image_layers(&mut ordered_images, &layout);

    let width = size.0.max(1) as usize;
    let height = size.1.max(1) as usize;
    let image_clip = layout.terminal_image_clip(snap, width as f32, height as f32);
    let surface = (width as f32, height as f32);

    let base = renderer41::paint::background_paint(
        renderer41::paint::terminal_base_paint(snap),
        surface_alpha.bg_alpha(),
        false,
    );
    let tab_sampled_at = sampled_at.unwrap_or_else(Instant::now);
    let (has_wallpaper, background_deadline) = paint_background(
        background,
        buffer,
        width,
        height,
        surface_alpha.pack_premultiplied(base.color, base.alpha),
        surface_alpha,
        tab_sampled_at,
    );
    let elapsed = tab_sampled_at.saturating_duration_since(app_started);
    let mut scene = renderer41::build_frame_overlay_scene(
        snap,
        frame.visible_images,
        mode,
        rows,
        chrome,
        overlays,
        &layout,
        gutter,
        surface,
        font_system,
        tab_sampled_at,
        bell_started,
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
        surface_alpha,
    );
    let deep_image_coverage = renderer41::paint::ImageCoverage::new(deep_image_rects);
    let cursor = terminal_cursor(snap, scene.command_editor, frame.cursor_blink_off)
        .map(|cursor| rows::VisibleCursor::new(snap, cursor));
    let row_paint = RowPaint {
        snap,
        rows,
        layout: &layout,
        width,
        height,
        has_wallpaper,
        surface_alpha,
    };
    rows::paint_backgrounds(buffer, &row_paint, cursor.as_ref(), &deep_image_coverage);
    if layout.gutter_px > 0.0 {
        paint_gutter_markers(buffer, width, height, snap, rows, &layout, surface_alpha);
    }
    images::paint_images(
        &mut terminal.images,
        buffer,
        width,
        height,
        images.between_background_and_text,
        &layout,
        image_clip,
        None,
        surface_alpha,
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

    rows::paint_cursor_overlay(buffer, &row_paint, cursor.as_ref());
    if let Some(plan) = scene.tab_bar.as_ref() {
        paint_tab_bar_layer(
            &mut OverlayPainter::with_alpha(
                font_system,
                glyph_cache,
                buffer,
                (width, height),
                surface_alpha,
            ),
            plan,
            layout.tab_bar_h,
            elapsed,
            false,
        );
    }
    images::paint_images(
        &mut terminal.images,
        buffer,
        width,
        height,
        images.above_text,
        &layout,
        image_clip,
        None,
        surface_alpha,
    );
    if snap.status_line_row.is_some() {
        paint_status_line_chrome(
            font_system,
            glyph_cache,
            snap,
            buffer,
            width,
            height,
            &layout,
            surface_alpha,
        );
    }
    let mut painter = OverlayPainter::with_alpha(
        font_system,
        glyph_cache,
        buffer,
        (width, height),
        surface_alpha,
    );
    paint_overlay_passes(&mut painter, &mut scene, &layout, elapsed);
    let bell_deadline = scene
        .bell
        .map(|_| tab_sampled_at + Duration::from_millis(16));
    let spark_deadline = scene
        .tab_spark_animates
        .then(|| tab_sampled_at + duration_until_next_phase(elapsed, TAB_SPARK_INTERVAL));
    PaintedFrame {
        ime_anchor: scene.ime_anchor,
        #[cfg(feature = "window")]
        consent_geometry: scene.consent_geometry,
        #[cfg(any(feature = "window", test))]
        gutter_px: scene.chrome_layout.gutter_px,
        #[cfg(any(feature = "window", test))]
        dialog_painted: true,
        next_redraw: spark_deadline
            .into_iter()
            .chain(background_deadline)
            .chain(bell_deadline)
            .min(),
    }
}

pub(super) fn paint_overlay_passes(
    painter: &mut OverlayPainter<'_>,
    scene: &mut FrameOverlayScene<'_>,
    layout: &FrameLayout,
    elapsed: Duration,
) {
    let (width, height) = (painter.surface.width, painter.surface.height);
    let surface_alpha = painter.surface.surface_alpha;
    for pass in OverlayPass::ORDER {
        match pass {
            OverlayPass::Bell => {
                if let Some(bell) = scene.bell {
                    fill_rect_rgba(
                        painter.surface.pixels,
                        width,
                        height,
                        rect_i32(0.0, 0.0, width as f32, height as f32),
                        bell.color,
                        bell.alpha,
                        surface_alpha,
                    );
                }
            }
            OverlayPass::Layer(OverlayLayer::Terminal) => {
                painter.paint(std::mem::take(&mut scene.terminal_overlay), layout);
                for label in scene.terminal_ghost.drain(..) {
                    painter.paint_label(label, layout, None);
                }
            }
            OverlayPass::DraggedTab => {
                if let Some(plan) = scene
                    .tab_bar
                    .as_ref()
                    .filter(|plan| plan.dragged_tab.is_some())
                {
                    paint_tab_bar_layer(painter, plan, layout.tab_bar_h, elapsed, true);
                }
            }
            OverlayPass::Layer(OverlayLayer::Overlay) => {
                for paint in scene.overlay.completion.drain(..) {
                    match paint {
                        CompletionPaint::Rects(rects) => painter.surface.paint_spans(rects),
                        CompletionPaint::Label { label, .. } => {
                            painter.paint_label(label, layout, None)
                        }
                    }
                }
                if let Some(menu) = scene.overlay.tab_menu.take() {
                    painter.paint(menu, &scene.chrome_layout);
                }
            }
            OverlayPass::TabTooltip => {
                if scene.top_overlay.tab_tooltip
                    && let Some(tooltip) = scene
                        .tab_bar
                        .as_ref()
                        .and_then(|plan| plan.tooltip.as_ref())
                {
                    paint_planned_tab_tooltip(
                        painter,
                        tooltip,
                        layout.tab_bar_h,
                        &scene.card_style,
                    );
                }
            }
            OverlayPass::Layer(OverlayLayer::Top) => {
                if let Some(tooltip) = scene.top_overlay.image_tooltip.take() {
                    painter.paint(tooltip, layout);
                }
                if let Some(popup) = scene.top_overlay.gutter_popup.take() {
                    painter.paint(popup, &scene.chrome_layout);
                }
            }
            OverlayPass::Layer(OverlayLayer::Toast) => {
                if let Some(toast) = scene.toast.take() {
                    painter.paint(toast, &scene.chrome_layout);
                }
            }
            OverlayPass::Layer(OverlayLayer::Dialog) => {
                if let Some(dialog) = scene.dialog.take() {
                    painter.paint(dialog, &scene.chrome_layout);
                }
            }
        }
    }
}

impl TerminalFrameCache {
    pub(super) fn prepare_frame<'a>(
        &mut self,
        terminal: &TerminalFrame<'a>,
        started: Instant,
    ) -> StartupFrame<'a> {
        let snap = terminal.snapshot;
        let mode = terminal.mode;
        self.paint.images.set_view(terminal.view_id);
        let frozen = mode.is_frozen();
        if self.frozen != frozen || matches!(mode, TerminalFrameMode::Frozen { refresh_rows: true })
        {
            self.rows.invalidate();
        }
        self.frozen = frozen;
        // Only the rows in the snapshot count toward command block height.
        let block_y_offset_rows = terminal_block_y_offset_rows(&snap.rows, snap);
        match self.rows.update_with_overlays(
            terminal.view_id,
            snap,
            terminal.selection,
            terminal.hovered_link,
        ) {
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

pub(super) fn build_startup_frame<'a>(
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

pub(super) fn next_startup_redraw_deadline(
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

pub(super) fn visible_blink_attrs(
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

#[cfg(test)]
#[test]
fn software_clears_the_bell_timer_when_the_flash_expires() {
    let now = Instant::now();
    let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
    let mut pixels = vec![0; 16 * 32];
    let mut paint = |painter: &mut Painter, at| {
        painter
            .paint(
                &mut pixels,
                16,
                32,
                terminal41::test_support::empty_snapshot(1, 1),
                Vec::new(),
                at,
            )
            .unwrap()
    };
    painter.bell(now);
    assert!(paint(&mut painter, now).next_redraw.is_some());
    assert_eq!(painter.bell_started, Some(now));

    assert_eq!(
        paint(&mut painter, now + Duration::from_secs(1)).next_redraw,
        None
    );
    assert_eq!(painter.bell_started, None);
    assert_eq!(
        paint(&mut painter, now + Duration::from_secs(2)).next_redraw,
        None
    );
}

#[cfg(test)]
#[test]
fn translucent_painter_outputs_premultiplied_base_explicit_cell_and_opaque_tab_bar() {
    let now = Instant::now();
    let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
    painter.set_opacity(0.5);
    assert!(painter.is_translucent());

    let mut snap = super::tests::test_snapshot(2, 1, &[0]);
    std::sync::Arc::make_mut(&mut snap.palette).bg = palette::Srgb::new(20, 40, 80);
    let row = Arc::make_mut(&mut snap.rows[0]);
    row.bg[0] = palette::Srgb::new(20, 40, 80);
    row.bg[1] = palette::Srgb::new(200, 100, 50);
    row.bg_source[1] = terminal41::ColorSource::Direct;
    let width = 2 * painter.fonts().cell_width();
    let tab_bar_h = renderer41::layout::tab_bar_height(painter.fonts().cell_height());
    let height = tab_bar_h + painter.fonts().cell_height();
    let mut pixels = vec![0; (width * height) as usize];
    let tabs = [renderer41::TabBarEntry::Tab(renderer41::TabInfo {
        label: "Shell",
        active: true,
        activity: None,
        drag_left: None,
    })];
    let chrome = FrameChrome {
        tabs: &tabs,
        ..FrameChrome::default()
    };
    painter.draw(
        &mut pixels,
        (width, height),
        TerminalFrame {
            view_id: ViewId(0),
            snapshot: &snap,
            images: &[],
            mode: TerminalFrameMode::Live,
            blink_sampled_at: now,
            selection: None,
            hovered_link: None,
        },
        &Overlays::default().resolve(),
        StartupChrome {
            sampled_at: Some(now),
            frame: chrome,
        },
    );

    let w = width as usize;
    // Tab bar chrome stays fully opaque (alpha = 255).
    assert_eq!(pixels[0] >> 24, 255);

    // Default-background cell 0 carries window opacity (~127) and premultiplied
    // RGB.
    let cell0 = pixels[tab_bar_h as usize * w + 1];
    assert_eq!(
        cell0,
        SurfaceAlpha::Premultiplied(127).pack_premultiplied(palette::Srgb::new(20, 40, 80), 127)
    );

    // Explicit SGR background cell 1 replaces the base at window opacity (127)
    // without double-blending against cell 0's base color.
    let cell1 = pixels[tab_bar_h as usize * w + painter.fonts().cell_width() as usize + 1];
    assert_eq!(
        cell1,
        SurfaceAlpha::Premultiplied(127).pack_premultiplied(palette::Srgb::new(200, 100, 50), 127)
    );
}

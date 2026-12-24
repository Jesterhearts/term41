use std::sync::Arc;
use std::time::Duration;

use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::GutterPopupLayout;
use renderer41::Overlays;
use renderer41::ResolvedOverlays;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::TabId;
use renderer41::TabMenuLayout;
use renderer41::card::CardStyle;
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
use renderer41::layout::terminal_block_y_offset_rows;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::row_blink_attrs;
use renderer41::row_cache::RowChanges;
use renderer41::row_cache::SnapshotRows;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;

use super::chrome::paint_command_editor;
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
use super::raster::pack_rgb;
use super::raster::rect_i32;
use super::rows::RowPaint;
use super::rows::{
    self,
};
use super::shaped_rows::ShapedRows;
use super::tab_bar::paint_tab_bar;
use super::tab_bar::paint_tab_tooltip;
use super::wallpaper::CachedBackground;
use super::wallpaper::paint_background;

/// Persistent shaping, glyph and image caches for a single terminal.
pub struct Painter {
    pub(super) font_system: FontSystem,
    app_started: Instant,
    pub(super) glyph_cache: GlyphCache,
    drcs_glyphs: Option<font41::DrcsGlyphMap>,
    gutter_enabled: bool,
    pub(super) background: Option<CachedBackground>,
    #[cfg(feature = "window")]
    font_state: Arc<()>,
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
            background: None,
            #[cfg(feature = "window")]
            font_state: Arc::default(),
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
            (width, height),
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

    pub(super) fn draw(
        &mut self,
        buffer: &mut [u32],
        size: (u32, u32),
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
        backing: u32,
        now: Instant,
    ) -> (bool, Option<Instant>) {
        paint_background(
            self.background.as_mut(),
            buffer,
            width,
            height,
            backing,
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
    pub(super) next_redraw: Option<Instant>,
}

#[derive(Default)]
pub(super) struct StartupChrome<'a> {
    // A retained terminal scene freezes blink, but the window's tabs and
    // bell must keep advancing. Embedders can supply their own frame clock.
    pub(super) sampled_at: Option<Instant>,
    pub(super) frame: FrameChrome<'a>,
}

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
    let mut layout = FrameLayout::for_snapshot(font_system, gutter, !tabs.is_empty(), size.1, snap);
    layout.block_y_offset = frame.block_y_offset_rows as f32 * layout.cell_h;
    let mut ordered_images: Vec<_> = frame.visible_images.iter().collect();
    let images = order_image_layers(&mut ordered_images, &layout);

    let width = size.0.max(1) as usize;
    let height = size.1.max(1) as usize;
    let image_clip = layout.terminal_image_clip(snap, width as f32, height as f32);
    let tab_bar_h = layout.tab_bar_h.round() as i32;

    let base = renderer41::paint::background_paint(
        renderer41::paint::terminal_base_paint(snap),
        255,
        false,
    );
    let tab_sampled_at = sampled_at.unwrap_or_else(Instant::now);
    let (has_wallpaper, background_deadline) = paint_background(
        background,
        buffer,
        width,
        height,
        pack_rgb(base.color),
        tab_sampled_at,
    );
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

    let chrome_layout = layout.chrome_layout(font_system, gutter);
    paint_status_line_chrome(
        font_system,
        glyph_cache,
        snap,
        buffer,
        width,
        height,
        &layout,
    );
    let mut overlay_painter =
        OverlayPainter::new(font_system, glyph_cache, buffer, (width, height));
    let terminal_anchor =
        overlay_painter.paint_terminal(snap, &layout, overlays.terminal_preedit());
    if let Some(command_editor) = chrome.completion_editor {
        paint_command_editor(&mut overlay_painter, snap, rows, command_editor, &layout);
    }
    if chrome.show_tab_tooltip
        && let Some(tooltip) = tab_bar.tooltip.as_ref()
    {
        paint_tab_tooltip(
            overlay_painter.font_system,
            overlay_painter.glyph_cache,
            snap,
            overlay_painter.surface.pixels,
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
    let surface = (width as f32, height as f32);
    let style = CardStyle::new(&snap.palette, chrome_layout.cell_h);
    if gutter > 0
        && let Some(popup) = chrome.gutter_popup
    {
        let menu = GutterPopupLayout::new(
            popup,
            (chrome_layout.cell_w, chrome_layout.cell_h),
            chrome_layout.tab_bar_h,
            chrome_layout.gutter_px,
            surface,
        );
        let overlay = menu.to_overlay(&style, overlay_painter.font_system);
        overlay_painter.paint(overlay, &chrome_layout);
    }
    if let Some((x, hovered)) = chrome.tab_menu {
        let menu = TabMenuLayout::new(
            x,
            (chrome_layout.cell_w, chrome_layout.cell_h),
            chrome_layout.tab_bar_h,
            surface,
        );
        let overlay = menu.to_overlay(hovered, &style, overlay_painter.font_system);
        overlay_painter.paint(overlay, &chrome_layout);
    }
    let dialog_anchor = overlay_painter.paint_top(overlays, &chrome_layout, &snap.palette);

    #[cfg(feature = "window")]
    let consent_geometry =
        renderer41::consent::ConsentGeometry::from_layout(&chrome_layout, surface);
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

impl TerminalFrameCache {
    pub(super) fn prepare_frame<'a>(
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

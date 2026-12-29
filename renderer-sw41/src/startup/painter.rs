use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::Overlays;
use renderer41::ResolvedOverlays;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::PaneFrame;
use renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::SplitFrame;
use renderer41::frame_state::TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::blink_phase_off;
use renderer41::frame_state::cursor_blink_phase;
use renderer41::frame_state::cursor_blink_phase_off;
use renderer41::frame_state::next_text_blink_deadline;
use renderer41::frame_state::terminal_cursor_blinks;
use renderer41::layout::tab_bar_height;
use renderer41::layout::terminal_block_y_offset_rows;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::row_blink_attrs;
use renderer41::row_cache::RowChanges;
use renderer41::row_cache::SnapshotRows;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;
use view41::ViewId;
use view41::ViewRect;

use super::alpha::SurfaceAlpha;
use super::glyph_cache::GlyphCache;
use super::images::ImageCache;
#[cfg(feature = "window")]
use super::presenter::startup_grid_dimensions;
use super::shaped_rows::ShapedRows;
use super::wallpaper::CachedBackground;
#[cfg(feature = "window")]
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
        let tab_bar_h = if chrome.frame.tabs.is_empty() {
            0
        } else {
            tab_bar_height(self.font_system.cell_height())
        };
        let panes = [PaneFrame {
            view_id: terminal.view_id,
            rect: ViewRect::new(0, tab_bar_h, size.0, size.1.saturating_sub(tab_bar_h)),
            focused: true,
            terminal,
            command_editor: chrome.frame.command_editor,
        }];
        let split = SplitFrame {
            panes: &panes,
            dividers: &[],
            inactive_dim: 0.0,
        };
        self.draw_split(buffer, size, split, overlays, chrome)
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
#[allow(clippy::too_many_arguments)]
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
    super::split::paint_prepared_single_pane(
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

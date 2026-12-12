mod images;
mod overlays;
mod tab_bar;
pub use drag_preview::DragPreviewImage;
pub use drag_preview::DragPreviewImages;
pub use drag_preview::drag_preview;
mod drag_preview;

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

#[cfg(test)]
use config41::ColorPalette;
use config41::CursorShape;
use font41::FontSystem;
use font41::RasterizedGlyph;
use font41::attrs::CellAttrs;
use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;
use images::paint_cached_background;
use images::paint_visible_images;
use palette::Srgb;
use renderer41::CURSOR_BLINK_HALF_PERIOD;
use renderer41::GUTTER_MENU_ITEMS;
use renderer41::GutterPopup;
use renderer41::Overlays;
use renderer41::POPUP_WIDTH_CELLS;
use renderer41::TAB_MENU_ITEMS;
use renderer41::TAB_MENU_WIDTH_CELLS;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::TabBarEntry;
use renderer41::TabBarHover;
use renderer41::TabContextMenu;
use renderer41::TabId;
use renderer41::activity_animates;
use renderer41::card::CardPaint;
use renderer41::card::CardStyle;
use renderer41::card::card_item_paint;
use renderer41::card::card_paint;
use renderer41::compute_gutter_width;
use renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::blink_phase_off;
use renderer41::frame_state::cursor_blink_phase;
use renderer41::frame_state::duration_until_next_phase;
use renderer41::frame_state::next_text_blink_deadline;
use renderer41::gutter_popup_origin;
#[cfg(test)]
use renderer41::layout::ClipRect;
use renderer41::layout::FrameLayout;
use renderer41::layout::command_cursor_shape;
use renderer41::layout::image_render_order;
use renderer41::layout::row_hidden_by_sticky_prompt;
use renderer41::layout::snapshot_row_y;
use renderer41::layout::terminal_block_y_offset_rows;
use renderer41::layout::visible_command_editor;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::command_completion;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::cell_background_spans;
use renderer41::paint::gutter_fill_bg_for_col0;
use renderer41::paint::gutter_marker_rgb;
use renderer41::paint::resolve_painted_cell;
use renderer41::paint::status_line_label_row;
use renderer41::paint::text_cursor;
use renderer41::paint::visible_row_cols;
use renderer41::row_cache::SnapshotRows;
use renderer41::text::collect_row_glyphs;
use renderer41::text::drcs_geometry_class;
use renderer41::text::raster_glyph_x;
use renderer41::text::raster_terminal_glyph_y;
use renderer41::text::terminal_ink_rows;
use smol_str::SmolStr;
use softbuffer::Context;
use softbuffer::Surface;
use tab_bar::paint_tab_bar;
use tab_bar::paint_tab_tooltip;
use terminal41::LineAttr;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use winit::window::Window;

type StartupGlyphKey = (
    usize,
    u16,
    u8,
    bool,
    Option<font41::DrcsGeometryClass>,
    Option<[u8; 3]>,
    u32,
    [u32; 2],
);

const GLYPH_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHED_BITMAP_BYTES: usize = 64 * 1024;

struct CachedGlyph {
    raster: RasterizedGlyph,
    ink_rows: Option<(u32, u32)>,
}

impl std::ops::Deref for CachedGlyph {
    type Target = RasterizedGlyph;

    fn deref(&self) -> &Self::Target {
        &self.raster
    }
}

struct GlyphCache {
    rasters: lru::LruCache<StartupGlyphKey, Arc<CachedGlyph>>,
    bytes: usize,
}

impl GlyphCache {
    fn new() -> Self {
        Self {
            rasters: lru::LruCache::unbounded(),
            bytes: 0,
        }
    }

    fn clear(&mut self) {
        self.rasters.clear();
        self.bytes = 0;
    }

    fn insert_miss(
        &mut self,
        key: StartupGlyphKey,
        glyph: &Arc<CachedGlyph>,
    ) {
        debug_assert!(!self.rasters.contains(&key));
        if glyph.bitmap.capacity() > MAX_CACHED_BITMAP_BYTES {
            return;
        }
        let cost = glyph_cache_cost(glyph);
        while self.bytes + cost > GLYPH_CACHE_BYTES {
            let (_, oldest) = self.rasters.pop_lru().unwrap();
            self.bytes -= glyph_cache_cost(&oldest);
        }
        self.rasters.put(key, glyph.clone());
        self.bytes += cost;
    }
}

fn glyph_cache_cost(glyph: &CachedGlyph) -> usize {
    // Charge for the raster and its entry even for empty bitmaps. The fixed
    // charge estimates the key, reference counts, list links and table slots.
    glyph.bitmap.capacity()
        + size_of::<CachedGlyph>()
        + size_of::<StartupGlyphKey>()
        + size_of::<[usize; 8]>()
}

struct CachedBackground {
    path: PathBuf,
    playback: BackgroundPlayback,
    frame: Option<Arc<BackgroundFrame>>,
    dim: f32,
}

impl CachedBackground {
    fn set_dim(
        &mut self,
        dim: f32,
    ) {
        self.dim = dim;
        self.playback.set_active(dim != 0.0);
    }

    fn paint(
        &mut self,
        buffer: &mut [u32],
        width: usize,
        height: usize,
    ) -> (bool, Option<Instant>) {
        if self.dim == 0.0 {
            return (false, None);
        }
        if let Some(frame) = self.playback.advance() {
            self.frame = Some(frame);
        }
        let has_wallpaper = self
            .frame
            .as_ref()
            .is_some_and(|frame| paint_cached_background(buffer, width, height, frame, self.dim));
        let sampled_at = Instant::now();
        let deadline = self
            .playback
            .next_frame_in()
            .map(|delay| sampled_at + delay);
        (has_wallpaper, deadline)
    }
}

struct StartupFrame {
    snap: TermSnapshot,
    visible_images: Vec<VisibleImage>,
    block_y_offset_rows: u32,
    cursor_visible: bool,
    blink_off: bool,
    rapid_blink_off: bool,
}

#[derive(Default)]
struct TerminalFrameCache {
    frozen: bool,
    rows: SnapshotRows,
    captured_selection: Option<Arc<terminal41::selection::CapturedSelection>>,
}

pub struct StartupPresenter {
    _context: Context<Arc<Window>>,
    surface: Surface<Arc<Window>, Arc<Window>>,
    font_system: FontSystem,
    app_started: Instant,
    glyph_cache: GlyphCache,
    drcs_glyphs: Option<font41::DrcsGlyphMap>,
    gutter_enabled: bool,
    background: Option<CachedBackground>,
    bell_started: Option<Instant>,
    first_frame: bool,
    terminal: TerminalFrameCache,
    ime_cursor_area: Option<(f32, f32, f32, f32)>,
}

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
            font_system,
            app_started,
            glyph_cache: GlyphCache::new(),
            ime_cursor_area: None,
            drcs_glyphs: None,
            gutter_enabled,
            background: None,
            bell_started: None,
            first_frame: true,
            terminal: TerminalFrameCache::default(),
        })
    }

    pub fn sync_loaded_fonts(&mut self) -> bool {
        let changed = self.font_system.sync_loaded_fonts();
        if changed {
            self.glyph_cache.clear();
        }
        changed
    }

    pub fn font_system(&self) -> &FontSystem {
        &self.font_system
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
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        self.surface.resize(width, height)?;
        let mut buffer = self.surface.buffer_mut()?;
        buffer.fill(0);
        window.pre_present_notify();
        buffer.present()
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
        self.font_system = fonts;
        self.gutter_enabled = gutter;
        self.glyph_cache.clear();
        self.terminal.rows.invalidate();
    }

    pub fn set_background(
        &mut self,
        background: Option<(PathBuf, Option<BackgroundPlayback>)>,
        dim: f32,
        replace: bool,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        if !replace
            && let Some(current) = &mut self.background
            && background
                .as_ref()
                .is_some_and(|(path, _)| *path == current.path)
            && current.playback.is_usable()
        {
            current.set_dim(dim);
            return;
        }
        self.background = background.and_then(|(path, playback)| {
            let mut playback = playback?;
            playback.set_active(dim != 0.0);
            Some(CachedBackground {
                path,
                playback,
                frame: None,
                dim,
            })
        });
    }

    pub fn notify_bell(&mut self) {
        self.bell_started = Some(Instant::now());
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
        self.background = Some(CachedBackground {
            path,
            playback,
            frame: Some(first),
            dim,
        });
    }

    pub fn present(
        &mut self,
        window: &Arc<Window>,
        tab_id: TabId,
        mut snap: TermSnapshot,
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

        let cell_w = self.font_system.cell_width as i32;
        let cell_h = self.font_system.cell_height as i32;
        let gutter_w = if self.gutter_enabled {
            compute_gutter_width(self.font_system.cell_width) as i32
        } else {
            0
        };
        let selection_changed = match (&self.terminal.captured_selection, &captured_selection) {
            (Some(old), Some(new)) => !Arc::ptr_eq(old, new),
            (None, None) => false,
            _ => true,
        };
        if selection_changed {
            self.terminal.rows.invalidate();
        }
        if let Some(selection) = &captured_selection {
            selection.apply_highlights(&mut snap);
        }
        let mut frame = self.terminal.prepare_frame(
            tab_id,
            snap,
            visible_images,
            self.app_started,
            sampled_at,
            mode,
        );
        let snap = &frame.snap;
        let terminal_deadline = (!mode.is_frozen())
            .then(|| next_startup_redraw_deadline(&frame, self.app_started, sampled_at))
            .flatten();
        if self.drcs_glyphs.as_ref().is_none_or(|glyphs| {
            !Arc::ptr_eq(glyphs, &snap.drcs_glyphs)
                && !(glyphs.is_empty() && snap.drcs_glyphs.is_empty())
        }) {
            self.glyph_cache.clear();
            self.drcs_glyphs = Some(snap.drcs_glyphs.clone());
        }
        let command_editor = visible_command_editor(command_editor, snap);
        let mut layout = FrameLayout::for_snapshot(
            &self.font_system,
            gutter_w as u32,
            !tabs.is_empty(),
            size.height,
            snap,
        );
        layout.block_y_offset = frame.block_y_offset_rows as f32 * layout.cell_h;
        frame
            .visible_images
            .sort_by(|left, right| image_render_order(left, right, &layout));
        let first_over_text = frame
            .visible_images
            .partition_point(|image| image.z_index < 0);
        let (under_text, over_text) = frame.visible_images.split_at(first_over_text);
        let first_over_background = under_text
            .partition_point(|image| image.z_index < renderer41::layout::IMAGE_CELL_BACKGROUND_Z);
        let (under_background, over_background) = under_text.split_at(first_over_background);

        let width = width.get() as usize;
        let height = height.get() as usize;
        let baseline = self.font_system.baseline_offset();
        let image_clip = layout.terminal_image_clip(&frame.snap, width as f32, height as f32);
        let tab_bar_h = layout.tab_bar_h.round() as i32;

        clear(
            buffer.as_mut(),
            pack_rgb(renderer41::paint::terminal_base_background(&frame.snap)),
        );
        let (has_wallpaper, background_deadline) = self
            .background
            .as_mut()
            .map_or((false, None), |background| {
                background.paint(buffer.as_mut(), width, height)
            });
        let has_background = has_wallpaper || !under_background.is_empty();
        let tab_sampled_at = Instant::now();
        let tab_tooltip = paint_tab_bar(
            &mut self.font_system,
            &mut self.glyph_cache,
            &frame.snap,
            buffer.as_mut(),
            tabs,
            new_tab_text,
            cell_w,
            width,
            height,
            tab_bar_h,
            hovered_button,
            maximized,
            tab_sampled_at.duration_since(self.app_started),
        );
        paint_visible_images(
            buffer.as_mut(),
            width,
            height,
            under_background,
            &layout,
            image_clip,
        );
        let terminal_cursor_visible = frame.cursor_visible;
        let cursor_shape = command_cursor_shape(frame.snap.cursor_style.shape, command_editor);
        let block_cursor = match cursor_shape {
            CursorShape::Block if terminal_cursor_visible => frame
                .snap
                .cursor
                .map(|(row, col)| text_cursor(&frame.snap, row, col)),
            _ => None,
        };
        let terminal_bottom = frame.snap.status_line_row.map_or(height as f32, |row| {
            snapshot_row_y(row, &frame.snap, &layout)
        });

        let drawable_rows = frame.snap.rows.iter().filter_map(|row| {
            let row_idx = row.screen_row;
            let block_cursor = block_cursor
                .as_ref()
                .filter(|cursor| cursor.rows.contains(&(row_idx as i32)))
                .map(|cursor| (row_idx, cursor.col));
            if row_hidden_by_sticky_prompt(row, &frame.snap, &layout) {
                return None;
            }
            let row_top = snapshot_row_y(row_idx, &frame.snap, &layout);
            let bottom = if frame.snap.status_line_row == Some(row_idx) {
                height as f32
            } else {
                terminal_bottom
            };
            if pixel_edge(row_top) >= pixel_edge(bottom) {
                // Shifted rows can fall below the status row.
                return None;
            }
            let cell_w =
                layout.cell_w * f32::from(row.line_attr.text_layout().0.columns_per_cell());
            Some((row, row_idx, row_top, cell_w, block_cursor))
        });

        for (row, row_idx, row_top, effective_cell_w, block_cursor) in drawable_rows.clone() {
            if !row.block_separator {
                paint_row_backgrounds(
                    buffer.as_mut(),
                    width,
                    height,
                    &frame.snap,
                    row,
                    row_idx,
                    row_top,
                    effective_cell_w,
                    layout.cell_h,
                    gutter_w,
                    block_cursor,
                    has_background,
                );
            }
        }
        paint_visible_images(
            buffer.as_mut(),
            width,
            height,
            over_background,
            &layout,
            image_clip,
        );

        for (row, row_idx, row_top, effective_cell_w, block_cursor) in drawable_rows {
            if row.block_separator {
                let (x, y, w, h) =
                    renderer41::decorations::block_separator_span(&frame.snap, row_top, &layout);
                fill_rect_rgba(
                    buffer.as_mut(),
                    width,
                    height,
                    rect_i32(x, y, w, h),
                    renderer41::paint::block_separator_foreground(&frame.snap, has_wallpaper),
                    72,
                );
                continue;
            }
            let visible_cols = visible_row_cols(&frame.snap, row);

            paint_row_decorations(
                buffer.as_mut(),
                width,
                height,
                &frame.snap,
                row,
                row_idx,
                row_top,
                effective_cell_w,
                layout.cell_h,
                gutter_w,
                block_cursor,
                has_background,
            );

            let glyphs = collect_row_glyphs(
                &mut self.font_system,
                &frame.snap,
                row,
                row_idx,
                visible_cols,
                block_cursor,
                frame.blink_off,
                frame.rapid_blink_off,
            );

            for glyph in glyphs {
                let raster_scale = glyph.raster_scale();
                let raster = cached_glyph_with_scale(
                    &mut self.glyph_cache,
                    &self.font_system,
                    glyph.font_index,
                    glyph.glyph_id,
                    glyph.cells_wide,
                    glyph.synth_bold,
                    drcs_geometry_class(&frame.snap)
                        .map(|geometry| (geometry, frame.snap.drcs_glyphs.clone())),
                    [glyph.fg.red, glyph.fg.green, glyph.fg.blue],
                    glyph.x_scale,
                    raster_scale,
                );
                if raster.width == 0 || raster.height == 0 {
                    continue;
                }

                let Some(x) = raster_glyph_x(
                    glyph.col as f32 * effective_cell_w + gutter_w as f32,
                    layout.cell_w,
                    glyph.layout,
                    raster.bearing_x as f32 / raster_scale[0] + glyph.x_offset,
                    0.0..raster.width as f32,
                    raster_scale[0],
                ) else {
                    continue;
                };
                let Some(y) = raster_terminal_glyph_y(
                    glyph.fills_cell,
                    row_top,
                    layout.cell_h,
                    glyph.layout,
                    baseline - raster.bearing_y as f32 / raster_scale[1] - glyph.y_offset,
                    0.0..raster.height as f32,
                    terminal_ink_rows(
                        raster.ink_rows,
                        raster.is_color,
                        layout.cell_h,
                        self.font_system.cell_height,
                    ),
                    raster_scale[1],
                ) else {
                    continue;
                };
                blit_glyph_region(
                    buffer.as_mut(),
                    width,
                    height,
                    x,
                    y,
                    &raster,
                    glyph.fg,
                    (
                        renderer41::text::italic_shear(glyph.synth_italic, glyph.layout),
                        glyph.layout.baseline_y(row_top, layout.cell_h, baseline),
                    ),
                );
            }
        }

        if gutter_w > 0 {
            paint_gutter_markers(buffer.as_mut(), width, height, &frame.snap, &layout);
        }
        paint_cursor_overlay(
            buffer.as_mut(),
            width,
            height,
            &frame.snap,
            terminal_cursor_visible,
            cursor_shape,
            &layout,
        );
        paint_visible_images(
            buffer.as_mut(),
            width,
            height,
            over_text,
            &layout,
            image_clip,
        );
        let bell_deadline = self.bell_started.and_then(|started| {
            let sampled_at = Instant::now();
            let alpha =
                renderer41::frame_state::bell_flash_alpha(sampled_at.duration_since(started))?;
            fill_rect_rgba(
                buffer.as_mut(),
                width,
                height,
                rect_i32(0.0, 0.0, width as f32, height as f32),
                Srgb::new(255, 255, 255),
                alpha,
            );
            Some(sampled_at + Duration::from_millis(16))
        });

        let chrome_layout = FrameLayout {
            cell_w: cell_w as f32,
            cell_h: cell_h as f32,
            ..layout
        };
        paint_status_line_chrome(
            &mut self.font_system,
            &mut self.glyph_cache,
            &frame.snap,
            buffer.as_mut(),
            width,
            height,
            &layout,
        );
        let mut overlay_painter = overlays::OverlayPainter {
            font_system: &mut self.font_system,
            glyph_cache: &mut self.glyph_cache,
            buffer: buffer.as_mut(),
            width,
            height,
        };
        let overlays = overlays.resolve();
        let modal_open = overlays.modal_open();
        let terminal_anchor =
            overlay_painter.paint_terminal(&frame.snap, &layout, overlays.terminal_preedit());
        let menu_open = tab_context_menu.is_some() || gutter_popup.is_some();
        if let Some(command_editor) =
            overlays.command_editor_for_completion(command_editor, menu_open)
            && !frame.snap.search_active
        {
            paint_command_editor(
                overlay_painter.font_system,
                overlay_painter.glyph_cache,
                &frame.snap,
                command_editor,
                &layout,
                overlay_painter.buffer,
                width,
                height,
            );
        }
        if !menu_open
            && !modal_open
            && let Some(tooltip) = tab_tooltip.as_ref()
        {
            paint_tab_tooltip(
                overlay_painter.font_system,
                overlay_painter.glyph_cache,
                &frame.snap,
                overlay_painter.buffer,
                width,
                height,
                tooltip,
                tab_bar_h,
            );
        }
        if let Some(pointer) = renderer41::overlay::image_tooltip_pointer(
            overlays.image_hover_pointer,
            menu_open,
            mode.is_frozen(),
            frame.snap.search_active,
            command_editor,
        ) && let Some(tooltip) = renderer41::overlay::image_tooltip(
            &frame.visible_images,
            pointer,
            &layout,
            &renderer41::card::CardStyle::new(&frame.snap.palette, layout.cell_h),
            (width as f32, height as f32),
            image_clip,
        ) {
            overlay_painter.paint(tooltip, &layout);
        }
        if gutter_w > 0
            && !modal_open
            && let Some(popup) = gutter_popup
        {
            paint_gutter_popup(
                &mut self.font_system,
                &mut self.glyph_cache,
                &frame.snap,
                buffer.as_mut(),
                width,
                height,
                popup,
                gutter_w,
                cell_w,
                cell_h,
                tab_bar_h,
            );
        }
        if let Some(menu) = tab_context_menu
            && !modal_open
        {
            paint_tab_context_menu(
                &mut self.font_system,
                &mut self.glyph_cache,
                &frame.snap,
                buffer.as_mut(),
                width,
                height,
                menu,
                cell_w,
                cell_h,
                tab_bar_h,
            );
        }
        let dialog_anchor = overlays::OverlayPainter {
            font_system: &mut self.font_system,
            glyph_cache: &mut self.glyph_cache,
            buffer: buffer.as_mut(),
            width,
            height,
        }
        .paint_top(&overlays, &chrome_layout, &frame.snap.palette);

        let presented = buffer.present();
        let consent_geometry = renderer41::card::ConsentGeometry {
            cell: (chrome_layout.cell_w, chrome_layout.cell_h),
            surface: (width as f32, height as f32),
            tab_bar_h: chrome_layout.tab_bar_h,
        };
        overlays.acknowledge_presentation(
            presented.is_ok(),
            consent_geometry,
            chrome_layout.gutter_px,
            Instant::now(),
        );
        if let Err(err) = presented {
            warn!("startup presenter: present failed: {err}");
            self.terminal.rows.invalidate();
            return Err(err);
        }
        self.terminal.captured_selection = captured_selection;

        let ime_anchor = overlays.ime_anchor(dialog_anchor, terminal_anchor);
        if let Some(area) = ime_anchor
            && self.ime_cursor_area != Some(area)
        {
            let (x, y, cell_w, cell_h) = area;
            window.set_ime_cursor_area(
                winit::dpi::PhysicalPosition::new(x as f64, y as f64),
                winit::dpi::PhysicalSize::new(cell_w as f64, cell_h as f64),
            );
            self.ime_cursor_area = Some(area);
        }

        if self.first_frame {
            self.first_frame = false;
            info!("TTFP: {} ms", self.app_started.elapsed().as_millis());
        }

        let spark_deadline = tabs
            .iter()
            .any(|entry| matches!(entry, TabBarEntry::Tab(tab) if activity_animates(tab.activity)))
            .then(|| {
                tab_sampled_at
                    + duration_until_next_phase(
                        tab_sampled_at.duration_since(self.app_started),
                        TAB_SPARK_INTERVAL,
                    )
            });
        Ok(terminal_deadline
            .into_iter()
            .chain(spark_deadline)
            .chain(background_deadline)
            .chain(bell_deadline)
            .min())
    }
}

pub fn startup_grid_dimensions(
    fonts: &FontSystem,
    gutter_enabled: bool,
    size: winit::dpi::PhysicalSize<u32>,
) -> (u32, u32) {
    let gutter = if gutter_enabled {
        compute_gutter_width(fonts.cell_width)
    } else {
        0
    };
    fonts.grid_dimensions(
        size.width.saturating_sub(gutter),
        size.height
            .saturating_sub(renderer41::layout::tab_bar_height(fonts.cell_height)),
    )
}

impl TerminalFrameCache {
    fn prepare_frame(
        &mut self,
        tab: TabId,
        mut snap: TermSnapshot,
        images: Vec<VisibleImage>,
        started: Instant,
        sampled_at: Instant,
        mode: TerminalFrameMode,
    ) -> StartupFrame {
        let frozen = mode.is_frozen();
        if self.frozen != frozen || matches!(mode, TerminalFrameMode::Frozen { refresh_rows: true })
        {
            self.rows.invalidate();
        }
        self.frozen = frozen;
        // Only the rows in the snapshot count toward command block height.
        let block_y_offset_rows = terminal_block_y_offset_rows(&snap.rows, &snap);
        self.rows.update(tab, &snap);
        snap.rows.clear();
        snap.rows.extend_from_slice(self.rows.rows());
        build_startup_frame(
            snap,
            images,
            block_y_offset_rows,
            sampled_at.duration_since(started),
        )
    }
}

fn build_startup_frame(
    snap: TermSnapshot,
    visible_images: Vec<VisibleImage>,
    block_y_offset_rows: u32,
    elapsed: Duration,
) -> StartupFrame {
    let blink_off = blink_phase_off(elapsed, TEXT_BLINK_HALF_PERIOD);
    let rapid_blink_off = blink_phase_off(elapsed, RAPID_TEXT_BLINK_HALF_PERIOD);
    let cursor_visible = cursor_visible_for_frame(&snap, elapsed);
    StartupFrame {
        snap,
        visible_images,
        block_y_offset_rows,
        cursor_visible,
        blink_off,
        rapid_blink_off,
    }
}

fn cursor_visible_for_frame(
    snap: &TermSnapshot,
    elapsed: Duration,
) -> bool {
    if snap.cursor.is_none() {
        return false;
    }
    if !snap.cursor_style.blink {
        return true;
    }
    !blink_phase_off(elapsed, CURSOR_BLINK_HALF_PERIOD)
}

fn next_startup_redraw_deadline(
    frame: &StartupFrame,
    started: Instant,
    frame_time: Instant,
) -> Option<Instant> {
    let elapsed = frame_time.duration_since(started);
    let cursor_deadline =
        startup_frame_has_cursor_blink(frame).then(|| cursor_blink_phase(frame_time, elapsed).1);
    let mut text_blink = CellAttrs::empty();
    for attr in [CellAttrs::BLINK, CellAttrs::RAPID_BLINK] {
        text_blink.set(attr, startup_frame_has_blinking_text(frame, attr));
    }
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

fn startup_frame_has_cursor_blink(frame: &StartupFrame) -> bool {
    frame.snap.cursor.is_some() && frame.snap.cursor_style.blink
}

fn startup_frame_has_blinking_text(
    frame: &StartupFrame,
    blink_attr: CellAttrs,
) -> bool {
    frame.snap.rows.iter().any(|row| {
        row.attrs
            .iter()
            .copied()
            .any(|attrs| attrs.contains(blink_attr) && blink_animation_enabled(&frame.snap, attrs))
    })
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
    let header_rows = usize::from(popup.duration_text.is_some());
    let total_rows = header_rows + GUTTER_MENU_ITEMS.len();
    let popup_w = (cell_w as f32 * POPUP_WIDTH_CELLS).round() as i32;
    let popup_h = total_rows as i32 * cell_h;
    let (popup_x, popup_y) = gutter_popup_origin(
        popup,
        popup_w as f32,
        popup_h as f32,
        cell_w as f32,
        tab_bar_h as f32,
        gutter_w as f32,
        width as f32,
        height as f32,
    );
    let popup_x = popup_x.round() as i32;
    let popup_y = popup_y.round() as i32;

    let style = CardStyle::new(&snap.palette, cell_h as f32);
    paint_card_spans(
        buffer,
        width,
        height,
        card_paint(
            (
                popup_x as f32,
                popup_y as f32,
                popup_w as f32,
                popup_h as f32,
            ),
            &style,
        ),
    );

    let margin = cell_w as f32 * 0.5;
    let max_chars = ((popup_w as f32 - margin * 2.0) / cell_w as f32).max(1.0) as usize;
    if let Some(duration) = popup.duration_text.as_ref() {
        let label: String = duration.chars().take(max_chars).collect();
        let row = label_row(&label, style.muted, style.surface, false);
        paint_shaped_label(
            font_system,
            glyph_cache,
            snap,
            buffer,
            width,
            height,
            &row,
            popup_x as f32 + margin,
            popup_y as f32,
        );
    }

    for (idx, item) in GUTTER_MENU_ITEMS.iter().enumerate() {
        let row_y = popup_y + (header_rows + idx) as i32 * cell_h;
        if popup.hovered_item == Some(idx) {
            paint_card_spans(
                buffer,
                width,
                height,
                card_item_paint(
                    (popup_x as f32, row_y as f32, popup_w as f32, cell_h as f32),
                    &style,
                    style.highlight,
                ),
            );
        }

        let label: String = item.label.chars().take(max_chars).collect();
        let row = label_row(&label, style.text, style.surface, false);
        paint_shaped_label(
            font_system,
            glyph_cache,
            snap,
            buffer,
            width,
            height,
            &row,
            popup_x as f32 + margin,
            row_y as f32,
        );
    }
}

fn paint_tab_context_menu(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    menu: &TabContextMenu,
    cell_w: i32,
    cell_h: i32,
    menu_y: i32,
) {
    let menu_w = (cell_w as f32 * TAB_MENU_WIDTH_CELLS).round() as i32;
    let menu_h = TAB_MENU_ITEMS.len() as i32 * cell_h;
    let menu_x = (menu.x.round() as i32).min(width as i32 - menu_w).max(0);

    let style = CardStyle::new(&snap.palette, cell_h as f32);
    paint_card_spans(
        buffer,
        width,
        height,
        card_paint(
            (menu_x as f32, menu_y as f32, menu_w as f32, menu_h as f32),
            &style,
        ),
    );

    let margin = cell_w as f32 * 0.5;
    let max_chars = ((menu_w as f32 - margin * 2.0) / cell_w as f32).max(1.0) as usize;
    for (idx, item) in TAB_MENU_ITEMS.iter().enumerate() {
        let item_y = menu_y + idx as i32 * cell_h;
        if menu.hovered_item == Some(idx) {
            paint_card_spans(
                buffer,
                width,
                height,
                card_item_paint(
                    (menu_x as f32, item_y as f32, menu_w as f32, cell_h as f32),
                    &style,
                    style.highlight,
                ),
            );
        }

        let label: String = item.label.chars().take(max_chars).collect();
        let row = label_row(&label, style.text, style.surface, false);
        paint_shaped_label(
            font_system,
            glyph_cache,
            snap,
            buffer,
            width,
            height,
            &row,
            menu_x as f32 + margin,
            item_y as f32,
        );
    }
}

fn label_row(
    text: &str,
    fg: Srgb<u8>,
    bg: Srgb<u8>,
    prompt_start: bool,
) -> RowSnapshot {
    let cells = renderer41::text::chrome_cells(text, usize::MAX);
    label_row_from_cells(cells, fg, bg, prompt_start)
}

fn label_row_from_cells(
    cells: Vec<smol_str::SmolStr>,
    fg: Srgb<u8>,
    bg: Srgb<u8>,
    prompt_start: bool,
) -> RowSnapshot {
    let len = cells.len();
    RowSnapshot {
        screen_row: 0,
        generation: 0,
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        fg: vec![fg; len],
        bg: vec![bg; len],
        fg_source: vec![terminal41::ColorSource::Direct; len],
        bg_source: vec![terminal41::ColorSource::Direct; len],
        attrs: vec![CellAttrs::default(); len],
        selected: vec![false; len],
        matched: vec![false; len],
        active_match: vec![false; len],
        cells,
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
        has_link: vec![false; len],
        underline_color: vec![None; len],
        prompt_start,
    }
}

fn paint_shaped_label(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    row: &RowSnapshot,
    x: f32,
    y: f32,
) {
    let glyphs = collect_row_glyphs(
        font_system,
        snap,
        row,
        u32::MAX,
        row.cells.len() as u32,
        None,
        false,
        false,
    );

    let baseline = font_system.baseline_offset();
    for glyph in glyphs {
        let color = row.fg[usize::from(glyph.col)];
        let raster = cached_glyph(
            glyph_cache,
            font_system,
            glyph.font_index,
            glyph.glyph_id,
            glyph.cells_wide,
            false,
            drcs_geometry_class(snap).map(|geometry| (geometry, snap.drcs_glyphs.clone())),
            [color.red, color.green, color.blue],
            glyph.x_scale,
        );
        if raster.width == 0 || raster.height == 0 {
            continue;
        }

        let gx = x
            + glyph.col as f32 * font_system.cell_width as f32
            + raster.bearing_x as f32
            + glyph.x_offset;
        let gy = y + baseline - raster.bearing_y as f32 - glyph.y_offset;
        blit_glyph(
            buffer,
            width,
            height,
            gx.round() as i32,
            gy.round() as i32,
            &raster,
            color,
        );
    }
}

/// Match the GPU's coverage rule: a pixel belongs to the span containing its
/// center.
fn pixel_span(
    start: f32,
    end: f32,
) -> (i32, i32) {
    let first = pixel_edge(start);
    let limit = pixel_edge(end);
    (first, limit - first)
}

fn pixel_edge(position: f32) -> i32 {
    (position - 0.5).ceil() as i32
}

fn paint_row_backgrounds(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    snap: &TermSnapshot,
    row: &RowSnapshot,
    row_idx: u32,
    row_top: f32,
    cell_w: f32,
    cell_h: f32,
    gutter_w: i32,
    block_cursor: Option<(u32, u32)>,
    has_background_image: bool,
) {
    let (y, row_height) = pixel_span(row_top, row_top + cell_h);
    for col in 0..visible_row_cols(snap, row) {
        let cell_x = gutter_w as f32 + col as f32 * cell_w;
        let painted =
            resolve_painted_cell(snap, row, row_idx, col, block_cursor, has_background_image);
        if col == 0
            && gutter_w > 0
            && let Some(gutter_bg) =
                gutter_fill_bg_for_col0(snap, row, row_idx, block_cursor, has_background_image)
        {
            fill_rect(
                buffer,
                width,
                height,
                0,
                y,
                gutter_w,
                row_height,
                pack_rgb(gutter_bg),
            );
        }
        for span in cell_background_spans(
            snap,
            row,
            row_idx,
            col,
            &painted,
            has_background_image,
            (cell_x, cell_w, width as f32),
        ) {
            let (x, width_px) = pixel_span(span.left, span.right);
            fill_rect(
                buffer,
                width,
                height,
                x,
                y,
                width_px,
                row_height,
                pack_rgb(span.color),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_row_decorations(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    snap: &TermSnapshot,
    row: &RowSnapshot,
    row_idx: u32,
    row_top: f32,
    cell_w: f32,
    cell_h: f32,
    gutter_w: i32,
    block_cursor: Option<(u32, u32)>,
    has_background_image: bool,
) {
    for col in 0..visible_row_cols(snap, row) {
        let cell_x = gutter_w as f32 + col as f32 * cell_w;
        let painted =
            resolve_painted_cell(snap, row, row_idx, col, block_cursor, has_background_image);
        renderer41::decorations::cell_decoration_spans(
            snap,
            row,
            col as usize,
            (cell_x, row_top, cell_w, cell_h),
            painted.fg,
            |(x, y, w, h), color| {
                let (x, w) = pixel_span(x, x + w);
                let (y, h) = pixel_span(y, y + h);
                fill_rect_rgba(buffer, width, height, PixelRect { x, y, w, h }, color, 255);
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_command_editor(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    editor: &commands41::CommandLineView,
    layout: &FrameLayout,
    buffer: &mut [u32],
    width: usize,
    height: usize,
) {
    let style = CardStyle::new(&snap.palette, font_system.cell_height as f32);
    for paint in command_completion(snap, editor, layout, &style) {
        match paint {
            CompletionPaint::Rects(rects) => paint_card_spans(buffer, width, height, rects),
            CompletionPaint::Label {
                label, background, ..
            } => {
                let row = label_row_from_cells(label.cells, label.color, background, false);
                paint_shaped_label(
                    font_system,
                    glyph_cache,
                    snap,
                    buffer,
                    width,
                    height,
                    &row,
                    label.x,
                    label.y,
                );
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
    let color = pack_rgb(snap.palette.status_line_fg);
    let gutter_w = layout.gutter_px.round() as i32;
    let total_w = width as i32;
    let border = renderer41::layout::status_border_thickness(layout.cell_h) as i32;
    fill_rect(buffer, width, height, 0, y, total_w, border, color);
    fill_rect(
        buffer,
        width,
        height,
        0,
        y + cell_h - border,
        total_w,
        border,
        color,
    );
    fill_rect(buffer, width, height, 0, y, border, cell_h, color);
    fill_rect(
        buffer,
        width,
        height,
        total_w - border,
        y,
        border,
        cell_h,
        color,
    );

    if gutter_w <= 0 {
        return;
    }
    let row = status_line_label_row("⟫", &snap.palette);
    let x = ((gutter_w - font_system.cell_width as i32) / 2).max(0) as f32;
    paint_shaped_label(
        font_system,
        glyph_cache,
        snap,
        buffer,
        width,
        height,
        &row,
        x,
        y as f32,
    );
}

fn blend_rgba_over(
    dst: u32,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> u32 {
    if a == 255 {
        return ((r as u32) << 16) | ((g as u32) << 8) | b as u32;
    }
    if a == 0 {
        return dst;
    }
    let alpha = a as u32;
    let inv = 255 - alpha;
    let dr = (dst >> 16) & 0xff;
    let dg = (dst >> 8) & 0xff;
    let db = dst & 0xff;
    let out_r = (r as u32 * alpha + dr * inv + 127) / 255;
    let out_g = (g as u32 * alpha + dg * inv + 127) / 255;
    let out_b = (b as u32 * alpha + db * inv + 127) / 255;
    (out_r << 16) | (out_g << 8) | out_b
}

fn paint_cursor_overlay(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    snap: &TermSnapshot,
    cursor_visible: bool,
    cursor_shape: CursorShape,
    layout: &FrameLayout,
) {
    if !cursor_visible || cursor_shape == CursorShape::Block {
        return;
    }
    let Some((row, col)) = snap.cursor else {
        return;
    };
    let cursor = text_cursor(snap, row, col);
    for row in &snap.rows {
        let index = row.screen_row as i32;
        if !cursor.rows.contains(&index)
            || cursor_shape == CursorShape::Underline && index != cursor.rows.end - 1
            || row_hidden_by_sticky_prompt(row, snap, layout)
        {
            continue;
        }
        let Some(([x, y, w, h], color)) =
            renderer41::paint::bar_cursor_rect(snap, row, cursor.col, cursor_shape, layout)
        else {
            continue;
        };
        let (x, w) = pixel_span(x, x + w);
        let (y, h) = pixel_span(y, y + h);
        fill_rect(buffer, width, height, x, y, w, h, pack_rgb(color));
    }
}

fn paint_gutter_markers(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    snap: &TermSnapshot,
    layout: &FrameLayout,
) {
    let gutter_w = layout.gutter_px.round() as i32;
    let cell_h = layout.cell_h.round() as i32;
    let bar_w = ((gutter_w as f32) * 0.6).max(3.0).round() as i32;
    let bar_x = (gutter_w - bar_w) / 2;
    let bar_h = ((cell_h as f32) * 0.9).round() as i32;
    let bar_y = (cell_h - bar_h) / 2;

    for row in &snap.rows {
        if !row.prompt_start {
            continue;
        }
        if row_hidden_by_sticky_prompt(row, snap, layout) {
            continue;
        }
        let color = gutter_marker_rgb(row.exit_status);
        let y = snapshot_row_y(row.screen_row, snap, layout).round() as i32;
        fill_rect(
            buffer,
            width,
            height,
            bar_x,
            y + bar_y,
            bar_w,
            bar_h,
            pack_rgb(Srgb::new(color[0], color[1], color[2])),
        );
    }
}

fn cached_glyph(
    cache: &mut GlyphCache,
    font_system: &FontSystem,
    font_index: usize,
    glyph_id: u16,
    cells_wide: u8,
    synthetic_bold: bool,
    drcs: Option<(font41::DrcsGeometryClass, font41::DrcsGlyphMap)>,
    foreground: [u8; 3],
    x_scale: f32,
) -> Arc<CachedGlyph> {
    cached_glyph_with_scale(
        cache,
        font_system,
        font_index,
        glyph_id,
        cells_wide,
        synthetic_bold,
        drcs,
        foreground,
        x_scale,
        [1.0; 2],
    )
}

fn cached_glyph_with_scale(
    cache: &mut GlyphCache,
    font_system: &FontSystem,
    font_index: usize,
    glyph_id: u16,
    cells_wide: u8,
    synthetic_bold: bool,
    drcs: Option<(font41::DrcsGeometryClass, font41::DrcsGlyphMap)>,
    foreground: [u8; 3],
    x_scale: f32,
    raster_scale: [f32; 2],
) -> Arc<CachedGlyph> {
    let drcs = drcs.filter(|_| font_index == font41::DRCS_FONT_INDEX);
    let key = (
        font_index,
        glyph_id,
        cells_wide,
        synthetic_bold,
        drcs.as_ref().map(|(geometry, _)| *geometry),
        font_system.colr_foreground(font_index, foreground),
        x_scale.to_bits(),
        raster_scale.map(f32::to_bits),
    );
    if let Some(glyph) = cache.rasters.get(&key) {
        return glyph.clone();
    }

    let context = drcs.as_ref().map(|(geometry, glyphs)| font41::DrcsContext {
        geometry: *geometry,
        glyphs,
    });
    let raster = font_system.rasterize_styled_glyph_with_scale(
        font_index,
        glyph_id,
        cells_wide as u32,
        context,
        foreground,
        synthetic_bold,
        x_scale,
        raster_scale,
    );
    let ink_rows = if font_index == font41::DRCS_FONT_INDEX {
        None
    } else {
        raster.ink_rows()
    };
    let glyph = Arc::new(CachedGlyph { raster, ink_rows });
    cache.insert_miss(key, &glyph);
    glyph
}

fn blit_glyph(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    dst_x: i32,
    dst_y: i32,
    glyph: &RasterizedGlyph,
    fg: Srgb<u8>,
) {
    let glyph_w = glyph.width as f32;
    let glyph_h = glyph.height as f32;
    blit_glyph_region(
        buffer,
        width,
        height,
        (dst_x as f32..dst_x as f32 + glyph_w, 0.0..glyph_w),
        (dst_y as f32..dst_y as f32 + glyph_h, 0.0..glyph_h),
        glyph,
        fg,
        (0.0, 0.0),
    );
}

fn blit_glyph_region(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    (x, tex_x): (std::ops::Range<f32>, std::ops::Range<f32>),
    (y, tex_y): (std::ops::Range<f32>, std::ops::Range<f32>),
    glyph: &RasterizedGlyph,
    fg: Srgb<u8>,
    (shear, baseline_y): (f32, f32),
) {
    let glyph_w = glyph.width as usize;
    let glyph_h = glyph.height as usize;
    let sample_x = (tex_x.end - tex_x.start) / (x.end - x.start);
    let sample_y = (tex_y.end - tex_y.start) / (y.end - y.start);
    let pixel_start = |edge: f32| (edge - 0.5).ceil().max(0.0) as usize;
    for py in pixel_start(y.start)..pixel_start(y.end).min(height) {
        let gy = (tex_y.start + (py as f32 + 0.5 - y.start) * sample_y) as usize;
        let shift = shear * (baseline_y - (py as f32 + 0.5));
        let left = x.start + shift;
        let right = x.end + shift;
        for px in pixel_start(left)..pixel_start(right).min(width) {
            let gx = (tex_x.start + (px as f32 + 0.5 - left) * sample_x) as usize;

            let src = (gy.min(glyph_h - 1) * glyph_w + gx.min(glyph_w - 1)) * 4;
            let alpha = glyph.bitmap[src + 3] as u32;
            if alpha == 0 {
                continue;
            }

            let (src_r, src_g, src_b) = if glyph.is_color {
                (
                    glyph.bitmap[src] as u32,
                    glyph.bitmap[src + 1] as u32,
                    glyph.bitmap[src + 2] as u32,
                )
            } else {
                (
                    fg.red as u32 * alpha / 255,
                    fg.green as u32 * alpha / 255,
                    fg.blue as u32 * alpha / 255,
                )
            };

            let idx = py * width + px;
            let dst = buffer[idx];
            let dst_r = (dst >> 16) & 0xFF;
            let dst_g = (dst >> 8) & 0xFF;
            let dst_b = dst & 0xFF;
            let inv = 255 - alpha;
            let out_r = src_r + dst_r * inv / 255;
            let out_g = src_g + dst_g * inv / 255;
            let out_b = src_b + dst_b * inv / 255;
            buffer[idx] = (out_r << 16) | (out_g << 8) | out_b;
        }
    }
}

fn clear(
    buffer: &mut [u32],
    color: u32,
) {
    buffer.fill(color);
}

#[derive(Clone, Copy)]
struct PixelRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn rect_i32(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> PixelRect {
    let (x, w) = pixel_span(x, x + w);
    let (y, h) = pixel_span(y, y + h);
    PixelRect { x, y, w, h }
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

fn fill_rect_rgba(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    rect: PixelRect,
    color: Srgb<u8>,
    alpha: u8,
) {
    if alpha == 255 {
        fill_rect(
            buffer,
            width,
            height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            pack_rgb(color),
        );
        return;
    }

    let left = rect.x.clamp(0, width as i32);
    let top = rect.y.clamp(0, height as i32);
    let right = (rect.x + rect.w).clamp(0, width as i32);
    let bottom = (rect.y + rect.h).clamp(0, height as i32);
    if left >= right || top >= bottom {
        return;
    }
    for row in top as usize..bottom as usize {
        let start = row * width + left as usize;
        let end = row * width + right as usize;
        for pixel in &mut buffer[start..end] {
            *pixel = blend_rgba_over(*pixel, color.red, color.green, color.blue, alpha);
        }
    }
}

fn fill_rect(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: u32,
) {
    let left = x.clamp(0, width as i32);
    let top = y.clamp(0, height as i32);
    let right = (x + w).clamp(0, width as i32);
    let bottom = (y + h).clamp(0, height as i32);
    if left >= right || top >= bottom {
        return;
    }
    for row in top as usize..bottom as usize {
        let start = row * width + left as usize;
        let end = row * width + right as usize;
        buffer[start..end].fill(color);
    }
}

fn pack_rgb(color: Srgb<u8>) -> u32 {
    ((color.red as u32) << 16) | ((color.green as u32) << 8) | color.blue as u32
}

#[cfg(test)]
mod tests {
    use renderer41::text::terminal_glyph_y;

    use super::*;

    #[cfg(feature = "oxideav")]
    #[test]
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
        };
        let mut buffer = [0; 1];
        assert_eq!(background.paint(&mut buffer, 1, 1), (false, None));
        assert!(Arc::ptr_eq(background.frame.as_ref().unwrap(), &first));
        background.set_dim(f32::EPSILON / 2.0);
        let (visible, deadline) = background.paint(&mut buffer, 1, 1);
        assert!(visible);
        assert!(deadline.is_some());
        background.set_dim(0.0);
        assert_eq!(background.paint(&mut buffer, 1, 1), (false, None));
    }

    #[test]
    fn last_column_block_cursor_leaves_the_margins_background_visible() {
        let mut snap = test_snapshot(2, 1, &[0]);
        snap.palette.cursor = Some(Srgb::new(255, 0, 0));
        for (has_wallpaper, explicit, right_color) in [
            (false, false, pack_rgb(snap.palette.bg)),
            (true, false, 0x00ff00),
            (true, true, 0x0000ff),
        ] {
            let row = Arc::make_mut(&mut snap.rows[0]);
            row.bg[1] = if explicit {
                Srgb::new(0, 0, 255)
            } else {
                snap.palette.bg
            };
            row.bg_source[1] = if explicit {
                terminal41::ColorSource::Direct
            } else {
                terminal41::ColorSource::Default
            };
            let mut buffer = [0x00ff00; 10];
            paint_row_backgrounds(
                &mut buffer,
                10,
                1,
                &snap,
                &snap.rows[0],
                0,
                0.0,
                4.0,
                1.0,
                0,
                Some((0, 1)),
                has_wallpaper,
            );
            assert_eq!(&buffer[4..8], &[0xff0000; 4]);
            assert_eq!(&buffer[8..10], &[right_color; 2]);
        }
    }

    #[test]
    fn software_blit_keeps_the_fairfax_accent_inside_its_row() {
        let mut fonts = FontSystem::new(None, 16.0, 4);
        let glyph = fonts
            .shape_row(&["\u{1e4c}".into()], &[CellAttrs::empty()])
            .remove(0);
        let raster = cached_glyph(
            &mut GlyphCache::new(),
            &fonts,
            glyph.font_index,
            glyph.glyph_id,
            glyph.cells_wide,
            false,
            None,
            [0; 3],
            glyph.x_scale,
        );
        let layout = renderer41::text::GlyphLayout::line(terminal41::LineAttr::Normal);
        let row_height = fonts.cell_height as usize;
        let y = terminal_glyph_y(
            false,
            1.0,
            row_height as f32,
            layout,
            fonts.baseline_offset() - raster.bearing_y as f32 - glyph.y_offset,
            0.0..raster.height as f32,
            raster.ink_rows,
        )
        .unwrap();
        let width = raster.width as usize;
        let height = row_height + 2;
        let mut buffer = vec![0; width * height];
        let x = 0.0..width as f32;
        blit_glyph_region(
            &mut buffer,
            width,
            height,
            (x.clone(), x),
            y,
            &raster,
            Srgb::new(255, 255, 255),
            (0.0, 0.0),
        );
        assert!(buffer[..width].iter().all(|&pixel| pixel == 0));
        assert!(buffer[width..2 * width].iter().any(|&pixel| pixel != 0));
        assert!(
            buffer[(row_height + 1) * width..]
                .iter()
                .all(|&pixel| pixel == 0)
        );
    }

    #[test]
    fn target_resolution_axes_have_distinct_software_cache_entries() {
        let mut fonts = FontSystem::new(None, 16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let mut cache = GlyphCache::new();
        let mut lookup = |raster_scale| {
            cached_glyph_with_scale(
                &mut cache,
                &fonts,
                glyph.font_index,
                glyph.glyph_id,
                glyph.cells_wide,
                false,
                None,
                [0; 3],
                glyph.x_scale,
                raster_scale,
            )
        };
        let natural = lookup([1.0; 2]);
        let wide = lookup([2.0, 1.0]);
        let tall = lookup([1.0, 2.0]);
        let doubled = lookup([2.0; 2]);
        assert!(wide.width > natural.width);
        assert_eq!(wide.height, natural.height);
        assert_eq!(tall.width, natural.width);
        assert!(tall.height > natural.height);
        assert_eq!(doubled.width, wide.width);
        assert_eq!(doubled.height, tall.height);
        for (scale, raster) in [
            ([1.0; 2], &natural),
            ([2.0, 1.0], &wide),
            ([1.0, 2.0], &tall),
            ([2.0; 2], &doubled),
        ] {
            assert!(Arc::ptr_eq(raster, &lookup(scale)));
        }
        let chrome = cached_glyph(
            &mut cache,
            &fonts,
            glyph.font_index,
            glyph.glyph_id,
            glyph.cells_wide,
            false,
            None,
            [0; 3],
            glyph.x_scale,
        );
        assert!(Arc::ptr_eq(&natural, &chrome));
        assert_eq!(cache.rasters.len(), 4);
    }

    #[test]
    fn double_height_halves_share_a_target_resolution_software_raster() {
        let mut fonts = FontSystem::new(None, 16.0, 2);
        let mut snap = test_snapshot(2, 2, &[0, 1]);
        let mut cache = GlyphCache::new();
        let mut rasters = Vec::new();
        for (index, line_attr) in [LineAttr::DoubleHeightTop, LineAttr::DoubleHeightBottom]
            .into_iter()
            .enumerate()
        {
            let row = Arc::make_mut(&mut snap.rows[index]);
            row.cells[0] = "H".into();
            row.line_attr = line_attr;
            let glyph = collect_row_glyphs(
                &mut fonts,
                &snap,
                &snap.rows[index],
                index as u32,
                1,
                None,
                false,
                false,
            )
            .remove(0);
            assert_eq!(glyph.raster_scale(), [2.0; 2]);
            rasters.push(cached_glyph_with_scale(
                &mut cache,
                &fonts,
                glyph.font_index,
                glyph.glyph_id,
                glyph.cells_wide,
                glyph.synth_bold,
                None,
                [glyph.fg.red, glyph.fg.green, glyph.fg.blue],
                glyph.x_scale,
                glyph.raster_scale(),
            ));
        }
        assert!(Arc::ptr_eq(&rasters[0], &rasters[1]));
        assert_eq!(cache.rasters.len(), 1);
    }

    #[test]
    fn target_resolution_blit_samples_each_physical_pixel_across_row_halves() {
        let raster = RasterizedGlyph {
            bitmap: (1..=16).flat_map(|red| [red, 0, 0, 255]).collect(),
            width: 4,
            height: 4,
            bearing_x: 0,
            bearing_y: 0,
            is_color: true,
        };
        let mut buffer = [0; 16];
        for (row_top, attr) in [
            (0.0, LineAttr::DoubleHeightTop),
            (2.0, LineAttr::DoubleHeightBottom),
        ] {
            let layout = renderer41::text::GlyphLayout::line(attr);
            let x = raster_glyph_x(0.0, 2.0, layout, 0.0, 0.0..4.0, 2.0).unwrap();
            let y = raster_terminal_glyph_y(false, row_top, 2.0, layout, 0.0, 0.0..4.0, None, 2.0)
                .unwrap();
            assert_eq!(x, (0.0..4.0, 0.0..4.0));
            assert_eq!(y, (row_top..row_top + 2.0, row_top..row_top + 2.0));
            blit_glyph_region(
                &mut buffer,
                4,
                4,
                x,
                y,
                &raster,
                Srgb::new(255, 255, 255),
                (0.0, 0.0),
            );
        }
        assert_eq!(
            buffer,
            std::array::from_fn(|index| ((index + 1) as u32) << 16)
        );
    }

    #[test]
    fn fitted_outline_has_a_distinct_software_cache_entry() {
        let mut fonts = FontSystem::new(None, 16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let mut cache = GlyphCache::new();
        let mut lookup = |scale| {
            cached_glyph(
                &mut cache,
                &fonts,
                glyph.font_index,
                glyph.glyph_id,
                glyph.cells_wide,
                false,
                None,
                [0; 3],
                scale,
            )
        };
        let natural = lookup(1.0);
        let fitted = lookup(0.5);
        assert!(fitted.width < natural.width);
        assert_eq!(fitted.height, natural.height);
        assert!(Arc::ptr_eq(&natural, &lookup(1.0)));
        assert!(Arc::ptr_eq(&fitted, &lookup(0.5)));
    }

    #[test]
    fn synthetic_bold_has_a_distinct_software_cache_entry() {
        let mut fonts = FontSystem::new(None, 16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[CellAttrs::empty()])
            .remove(0);
        let mut cache = GlyphCache::new();
        let mut lookup = |bold| {
            cached_glyph(
                &mut cache,
                &fonts,
                glyph.font_index,
                glyph.glyph_id,
                1,
                bold,
                None,
                [0; 3],
                glyph.x_scale,
            )
        };
        let regular = lookup(false);
        let bold = lookup(true);
        assert_ne!(regular.bitmap, bold.bitmap);
        assert!(Arc::ptr_eq(&regular, &lookup(false)));
        assert!(Arc::ptr_eq(&bold, &lookup(true)));
    }

    #[test]
    fn tab_menu_uses_the_same_label_colors_in_reverse_video() {
        let mut snap = test_snapshot(40, 12, &[0]);
        let mut fonts = FontSystem::new(None, 16.0, 1);
        let mut glyphs = GlyphCache::new();
        let menu = TabContextMenu {
            tab_id: renderer41::TabId(1),
            x: 24.0,
            hovered_item: None,
        };
        let mut paint = |snap: &TermSnapshot| {
            let mut buffer = vec![0; 440 * 200];
            let cell_w = fonts.cell_width as i32;
            let cell_h = fonts.cell_height as i32;
            paint_tab_context_menu(
                &mut fonts,
                &mut glyphs,
                snap,
                &mut buffer,
                440,
                200,
                &menu,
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
    fn resize_with_same_column_count_paints_the_extra_pixel() {
        let mut snap = test_snapshot(2, 1, &[0]);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.bg[0] = Srgb::new(255, 0, 0);
        row.bg[1] = Srgb::new(0, 0, 255);
        for width in [8, 9, 10, 11] {
            let mut buffer = vec![0; width];
            paint_row_backgrounds(
                &mut buffer,
                width,
                1,
                &snap,
                &snap.rows[0],
                0,
                0.0,
                4.0,
                1.0,
                0,
                None,
                false,
            );
            assert_eq!(&buffer[..4], &[0xff0000; 4]);
            assert!(buffer[4..].iter().all(|pixel| *pixel == 0x0000ff));
        }
    }

    #[test]
    fn bar_cursor_uses_double_width_cell_geometry_and_foreground() {
        let mut snap = test_snapshot(4, 1, &[0]);
        snap.cursor = Some((0, 1));
        snap.palette.cursor = None;
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.line_attr = terminal41::LineAttr::DoubleWidth;
        row.fg[1] = Srgb::new(0, 255, 0);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        let mut buffer = [0; 32 * 16];
        paint_cursor_overlay(&mut buffer, 32, 16, &snap, true, CursorShape::Beam, &layout);
        assert_eq!(&buffer[16..18], &[0x00ff00; 2]);
        assert_eq!(buffer[8], 0);
        snap.palette.cursor = Some(Srgb::new(255, 0, 0));
        paint_cursor_overlay(
            &mut buffer,
            32,
            16,
            &snap,
            true,
            CursorShape::Underline,
            &layout,
        );
        assert_eq!(&buffer[15 * 32 + 16..], &[0xff0000; 16]);
    }

    #[test]
    fn reverse_video_cursor_bars_change_the_painted_pixels() {
        let mut snap = test_snapshot(1, 1, &[0]);
        snap.cursor = Some((0, 0));
        snap.palette.cursor = None;
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::REVERSE;
        row.fg[0] = Srgb::new(255, 0, 0);
        row.bg[0] = Srgb::new(0, 0, 255);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            let off = [0xff0000; 8 * 16];
            let mut on = off;
            paint_cursor_overlay(&mut on, 8, 16, &snap, true, shape, &layout);
            assert_ne!(on, off);
            assert!(on.contains(&0x0000ff));
        }
    }

    #[test]
    fn preedit_and_candidate_anchor_use_the_wide_cursor_column() {
        let mut snap = test_snapshot(8, 1, &[0]);
        snap.input_caret = Some((0, 2));
        Arc::make_mut(&mut snap.rows[0]).line_attr = terminal41::LineAttr::DoubleWidth;
        let mut fonts = FontSystem::new(None, 16.0, 1);
        fonts.cell_width = 8;
        fonts.cell_height = 16;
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
        );
        assert_eq!(anchor, (32.0, 0.0, 16.0, 16.0));
        assert_eq!(
            renderer41::overlay::ime_anchor(&snap, &layout, None),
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
        let mut fonts = FontSystem::new(None, 16.0, 1);
        fonts.cell_width = 8;
        fonts.cell_height = 16;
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
    fn painting_the_same_label_reuses_cached_rasters() {
        let snap = test_snapshot(4, 1, &[0]);
        let row = label_row("AAAA", snap.palette.fg, snap.palette.bg, false);
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let mut cache = GlyphCache::new();
        let mut pixels = [0; 64 * 24];
        paint_shaped_label(
            &mut fonts,
            &mut cache,
            &snap,
            &mut pixels,
            64,
            24,
            &row,
            0.0,
            0.0,
        );
        assert_eq!(cache.rasters.len(), 1);
        let first = cache.rasters.peek_lru().unwrap().1.clone();
        paint_shaped_label(
            &mut fonts,
            &mut cache,
            &snap,
            &mut pixels,
            64,
            24,
            &row,
            0.0,
            0.0,
        );
        assert_eq!(cache.rasters.len(), 1);
        assert!(Arc::ptr_eq(&first, cache.rasters.peek_lru().unwrap().1));
    }

    #[test]
    fn a_working_set_of_513_glyphs_stays_cached() {
        let fonts = FontSystem::new(None, 18.0, 1);
        let mut cache = GlyphCache::new();
        let glyphs: Vec<_> = (1..2000)
            .filter_map(|id| {
                let glyph = cached_glyph(&mut cache, &fonts, 0, id, 1, false, None, [0; 3], 1.0);
                (!glyph.bitmap.is_empty()).then_some((id, glyph))
            })
            .take(513)
            .collect();
        assert_eq!(glyphs.len(), 513);
        for _ in 0..2 {
            for (id, glyph) in &glyphs {
                let again = cached_glyph(&mut cache, &fonts, 0, *id, 1, false, None, [0; 3], 1.0);
                assert!(
                    Arc::ptr_eq(glyph, &again),
                    "glyph {id} was rasterized again"
                );
            }
        }
    }

    #[test]
    fn a_cold_glyph_evicts_the_oldest_raster_at_the_byte_limit() {
        let glyph = Arc::new(CachedGlyph {
            raster: RasterizedGlyph {
                bitmap: vec![0; MAX_CACHED_BITMAP_BYTES],
                width: 128,
                height: 128,
                bearing_x: 0,
                bearing_y: 0,
                is_color: false,
            },
            ink_rows: None,
        });
        let mut cache = GlyphCache::new();
        let key = |id| {
            (
                0,
                id,
                1,
                false,
                None,
                None,
                1.0_f32.to_bits(),
                [1.0_f32.to_bits(); 2],
            )
        };
        let capacity = (GLYPH_CACHE_BYTES / glyph_cache_cost(&glyph)) as u16;
        for id in 0..capacity {
            cache.insert_miss(key(id), &glyph);
        }
        assert!(cache.rasters.get(&key(0)).is_some());
        cache.insert_miss(key(capacity), &glyph);
        assert_eq!(cache.rasters.len(), usize::from(capacity));
        assert!(cache.rasters.peek(&key(0)).is_some());
        assert!(cache.rasters.peek(&key(1)).is_none());
        assert!(cache.bytes <= GLYPH_CACHE_BYTES);
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn iterm_image_name_tooltip_follows_the_clipped_image() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(
            concat!(
                "\x1b]1337;File=inline=1;name=cGljdHVyZS5wbmc=;width=2;height=2:",
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
                "iZk9HQAAAABJRU5ErkJggg==\x07",
            )
            .as_bytes(),
        );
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
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 16.0,
        };
        let style = renderer41::card::CardStyle::new(term.palette(), layout.cell_h);
        let tooltip = |images: &[VisibleImage], pointer| {
            renderer41::overlay::image_tooltip(
                images,
                pointer,
                &layout,
                &style,
                (120.0, 96.0),
                ClipRect {
                    left: 12.0,
                    top: 24.0,
                    right: 120.0,
                    bottom: 96.0,
                },
            )
        };
        assert!(tooltip(&images, (13.0, 39.0)).is_none());
        assert!(tooltip(&images, (13.0, 47.0)).is_none());
        assert!(tooltip(&images, (11.0, 49.0)).is_none());
        let overlay = tooltip(&images, (13.0, 49.0)).unwrap();
        assert_eq!(overlay.labels[0].cells.concat(), "picture.png");

        let mut covering = images[0].clone();
        covering.name = None;
        covering.z_index += 1;
        covering.clip_cell = Some((0, 0));
        images.push(covering);
        assert!(tooltip(&images, (13.0, 49.0)).is_none());
        assert!(tooltip(&images, (21.0, 49.0)).is_some());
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
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 8.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        for pinned in [true, false] {
            Arc::make_mut(&mut snap.rows[0]).sticky_prompt = pinned;
            let clip = layout.terminal_image_clip(&snap, 16.0, 16.0);
            let mut pixels = [0u32; 16 * 16];
            paint_visible_images(&mut pixels, 16, 16, &images, &layout, clip);
            assert_eq!(pixels[0], if pinned { 0 } else { 0xff0000 });
            assert_eq!(pixels[8 * 16], 0xff0000);
            let style = renderer41::card::CardStyle::new(term.palette(), layout.cell_h);
            let hit = |y| {
                renderer41::overlay::image_tooltip(
                    &images,
                    (4.0, y),
                    &layout,
                    &style,
                    (16.0, 16.0),
                    clip,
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
        let frame = build_startup_frame(snap, Vec::new(), 0, sampled.duration_since(started));
        assert!(frame.cursor_visible);
        let deadline = next_startup_redraw_deadline(&frame, started, sampled).unwrap();
        assert_eq!(deadline, started + Duration::from_millis(500));
        assert!(deadline < presented);
    }

    #[test]
    fn find_keeps_the_query_suffix_and_caret_visible_when_text_is_wide() {
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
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
                match_count: 1,
                active_idx: 0,
            });
            let overlay =
                renderer41::overlay::search_bar(&snap, &layout, cols as f32 * layout.cell_w, None);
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
        };
        for (time, expected, animating) in [
            (now, 0xff0000, true),
            (now + Duration::from_secs(3), 0x0000ff, false),
        ] {
            let images = terminal41::view::visible_images(
                term.active(),
                term.viewport(),
                term.cell_height(),
                term.cell_width(),
                term.kitty_images(),
                term.palette(),
                time,
            )
            .collect();
            let frame = build_startup_frame(test_snapshot(80, 24, &[]), images, 0, Duration::ZERO);
            let mut buffer = [0u32; 1];
            let clip = layout.terminal_image_clip(&frame.snap, 1.0, 1.0);
            paint_visible_images(&mut buffer, 1, 1, &frame.visible_images, &layout, clip);
            assert_eq!(buffer[0], expected);
            assert_eq!(
                next_startup_redraw_deadline(&frame, now, now).is_some(),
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
    fn find_paints_below_the_last_match_and_status_row() {
        let mut fonts = FontSystem::new(None, 16.0, 1);
        fonts.cell_width = 8;
        fonts.cell_height = 16;
        let (width, height) = (80, 50);
        let mut snap = test_snapshot(10, 2, &[0, 1, 2]);
        snap.total_rows = 3;
        snap.status_line_row = Some(2);
        snap.search_active = true;
        snap.search = Some(terminal41::SearchSnapshot {
            query: "z".into(),
            pending: false,
            active_idx: 0,
            match_count: 1,
        });
        snap.cursor = None;
        let last_row = Arc::make_mut(&mut snap.rows[1]);
        last_row.cells[0] = "z".into();
        last_row.matched[0] = true;
        last_row.active_match[0] = true;
        let layout = FrameLayout::for_snapshot(&fonts, 0, false, height as u32, &snap);
        let mut pixels = vec![0; width * height];
        let mut glyph_cache = GlyphCache::new();
        paint_row_backgrounds(
            &mut pixels,
            width,
            height,
            &snap,
            &snap.rows[1],
            1,
            snapshot_row_y(1, &snap, &layout),
            layout.cell_w,
            layout.cell_h,
            0,
            None,
            false,
        );
        paint_status_line_chrome(
            &mut fonts,
            &mut glyph_cache,
            &snap,
            &mut pixels,
            width,
            height,
            &layout,
        );
        let last_match = 20 * width;
        let status_border = 36 * width;
        let find_band = 42 * width + width - 1;
        let match_pixel = pixels[last_match];
        assert_ne!(match_pixel, 0);
        let preedit = renderer41::PreeditState {
            text: "あ".into(),
            cursor: Some((0, 0)),
            field: renderer41::PreeditField::Find,
        };
        overlays::OverlayPainter {
            font_system: &mut fonts,
            glyph_cache: &mut glyph_cache,
            buffer: &mut pixels,
            width,
            height,
        }
        .paint_terminal(&snap, &layout, Some(&preedit));

        assert_eq!(pixels[last_match], match_pixel);
        assert_eq!(pixels[status_border], pack_rgb(snap.palette.status_line_fg));
        assert_eq!(pixels[find_band], pack_rgb(Srgb::new(24, 24, 32)));
        assert!(
            pixels[49 * width + 7 * 8..49 * width + 9 * 8]
                .contains(&pack_rgb(Srgb::new(180, 180, 220)))
        );
    }

    #[test]
    fn status_line_cache_padding_does_not_move_prompt_to_top() {
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 4, &[0, 4]);
        snap.total_rows = 5;
        snap.status_line_row = Some(4);
        snap.cursor = Some((0, 0));
        let now = Instant::now();
        let frame = cache.prepare_frame(
            TabId(1),
            snap,
            Vec::new(),
            now,
            now,
            TerminalFrameMode::Live,
        );

        assert_eq!(frame.snap.rows.len(), 5);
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
        let tab = TabId(1);
        let first = cache.prepare_frame(
            tab,
            snap.clone(),
            Vec::new(),
            now,
            now,
            TerminalFrameMode::Live,
        );
        let second = cache.prepare_frame(tab, snap, Vec::new(), now, now, TerminalFrameMode::Live);
        assert!(Arc::ptr_eq(&first.snap.rows[2], &second.snap.rows[2]));
    }

    #[test]
    fn painting_uses_the_host_scene_even_when_its_rows_have_the_same_generation() {
        let started = Instant::now();
        let tab = TabId(1);
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 3, &[0, 1, 2]);
        snap.input_caret = Some((1, 0));
        snap.cursor = snap.input_caret;
        Arc::make_mut(&mut snap.rows[1]).cells[0] = SmolStr::new_inline("A");
        let first = cache.prepare_frame(
            tab,
            snap.clone(),
            Vec::new(),
            started,
            started,
            TerminalFrameMode::Live,
        );
        assert_eq!(first.snap.rows[1].cells[0], "A");

        Arc::make_mut(&mut snap.rows[1]).cells[0] = SmolStr::new_inline("B");
        let frozen = cache.prepare_frame(
            tab,
            snap.clone(),
            Vec::new(),
            started,
            started,
            TerminalFrameMode::Frozen { refresh_rows: true },
        );
        assert_eq!(frozen.snap.rows[1].cells[0], "B");
        assert_eq!(frozen.snap.input_caret, Some((1, 0)));
        assert_eq!(frozen.blink_off, first.blink_off);

        Arc::make_mut(&mut snap.rows[1]).cells[0] = SmolStr::new_inline("C");
        snap.input_caret = Some((1, 1));
        let resumed = cache.prepare_frame(
            tab,
            snap,
            Vec::new(),
            started,
            started + TEXT_BLINK_HALF_PERIOD,
            TerminalFrameMode::Live,
        );
        assert_eq!(resumed.snap.rows[1].cells[0], "C");
        assert_eq!(resumed.snap.input_caret, Some((1, 1)));
        assert_ne!(resumed.blink_off, first.blink_off);

        let fonts = FontSystem::new(None, 16.0, 1);
        let height = fonts.cell_height * 3;
        let layout = FrameLayout::new(&fonts, 0, false, height);
        let positions = [&first, &frozen, &resumed].map(|frame| {
            let snap = &frame.snap;
            let anchor = renderer41::overlay::ime_anchor(snap, &layout, None).unwrap();
            let preedit = renderer41::overlay::preedit(
                snap,
                &renderer41::PreeditState {
                    text: "abc".into(),
                    cursor: None,
                    field: renderer41::PreeditField::Terminal,
                },
                &layout,
            );
            assert_eq!(
                (preedit.labels[0].x, preedit.labels[0].y),
                (anchor.0, anchor.1)
            );
            (anchor.0, anchor.1)
        });
        assert_eq!(positions[0], positions[1]);
        assert_eq!(positions[2].0, positions[0].0 + fonts.cell_width as f32);
    }

    pub(super) fn test_snapshot(
        cols: u32,
        rows: u32,
        row_indices: &[u32],
    ) -> TermSnapshot {
        let palette = ColorPalette::default();
        TermSnapshot {
            generation: 0,
            rows: row_indices
                .iter()
                .copied()
                .map(|row| test_row(row, cols, &palette).into())
                .collect(),
            total_rows: rows,
            viewport_rows: rows,
            viewport_cols: cols,
            viewport_offset: 0,
            status_line_row: None,
            status_display: terminal41::StatusDisplayKind::None,
            drcs_glyphs: std::sync::Arc::new(std::collections::HashMap::new()),
            drcs_generation: 0,
            dec_color: terminal41::dec_color_state_from_palette(&palette),
            palette,
            search_active: false,
            search: None,
            cursor: None,
            input_caret: None,
            cursor_style: config41::CursorStyle::default(),
            screen_reverse: false,
            on_alt_screen: false,
            command_editor_hidden: false,
            mouse_tracking: terminal41::MouseTracking::Off,
            synchronized_update_active: false,
            synchronized_scene: None,
            current_title: None,
            activity: None,
            reset_cached_rows: true,
        }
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

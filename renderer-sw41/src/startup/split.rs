//! Multi-pane software compositing for split views.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::Overlays;
use renderer41::ResolvedOverlays;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::card::CardStyle;
use renderer41::consent::ConsentGeometry;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::PaneDivider;
use renderer41::frame_state::PaneFrame;
use renderer41::frame_state::SplitFrame;
use renderer41::frame_state::TerminalFrame;
#[cfg(test)]
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::bell_flash_alpha;
use renderer41::frame_state::duration_until_next_phase;
use renderer41::frame_state::next_text_blink_deadline;
use renderer41::frame_state::terminal_cursor;
use renderer41::layout::FrameLayout;
use renderer41::layout::order_image_layers;
#[cfg(test)]
use renderer41::layout::tab_bar_height;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::ImeAnchor;
use renderer41::overlay::Overlay;
use renderer41::paint::ImageCoverage;
use renderer41::paint::TabBarPlan;
use renderer41::paint::bell_color;
use renderer41::paint::build_tab_bar_plan;
use renderer41::paint::divider_color;
use renderer41::paint::inactive_pane_dim_alpha;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use utils41::Instant;
use view41::ViewId;
use view41::ViewRect;

use super::alpha::SurfaceAlpha;
use super::chrome::paint_gutter_markers;
use super::chrome::paint_status_line_chrome;
use super::glyph_cache::GlyphCache;
use super::images;
use super::overlays::OverlayPainter;
use super::painter::FrameResult;
use super::painter::PaintedFrame;
use super::painter::Painter;
use super::painter::StartupChrome;
use super::painter::StartupFrame;
use super::painter::TerminalPaintCache;
use super::painter::next_startup_redraw_deadline;
use super::painter::visible_blink_attrs;
use super::raster::fill_rect_replace_rgba;
use super::raster::fill_rect_rgba;
use super::raster::rect_i32;
use super::rows;
use super::rows::RowPaint;
use super::tab_bar::paint_planned_tab_tooltip;
use super::tab_bar::paint_tab_bar_layer;
use super::wallpaper::CachedBackground;
use super::wallpaper::paint_background;
use super::wallpaper::paint_background_rect;

impl Painter {
    /// Rewrite the caller's entire row-major 0x00RRGGBB frame with multiple
    /// split panes and dividers.
    pub fn paint_split(
        &mut self,
        pixels: &mut [u32],
        width: u32,
        height: u32,
        split: SplitFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: &Overlays,
        now: Instant,
    ) -> Result<FrameResult, &'static str> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .ok_or("frame too large")?;
        if len == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 || len > pixels.len() {
            return Err("invalid frame dimensions or short buffer");
        }
        let resolved = overlays.resolve();
        let frame = self.draw_split(
            &mut pixels[..len],
            (width, height),
            split,
            &resolved,
            StartupChrome {
                sampled_at: Some(now),
                frame: chrome,
            },
        );
        Ok(FrameResult {
            next_redraw: frame.next_redraw,
            ime_anchor: frame.ime_anchor,
        })
    }

    pub(super) fn draw_split(
        &mut self,
        buffer: &mut [u32],
        size: (u32, u32),
        split: SplitFrame<'_>,
        overlays: &ResolvedOverlays<'_>,
        chrome: StartupChrome<'_>,
    ) -> PaintedFrame {
        if split.panes.is_empty() {
            return paint_empty_split(self, buffer, size, chrome);
        }

        draw_panes(self, buffer, size, split, overlays, chrome)
    }
}

fn paint_empty_split(
    painter: &mut Painter,
    buffer: &mut [u32],
    size: (u32, u32),
    chrome: StartupChrome<'_>,
) -> PaintedFrame {
    let width = size.0.max(1) as usize;
    let height = size.1.max(1) as usize;
    let now = chrome.sampled_at.unwrap_or_else(Instant::now);
    #[cfg(any(feature = "window", test))]
    let chrome_layout = {
        let gutter = if painter.gutter_enabled {
            renderer41::compute_gutter_width(painter.font_system.cell_width())
        } else {
            0
        };
        FrameLayout::new(
            &painter.font_system,
            gutter,
            !chrome.frame.tabs.is_empty(),
            size.1,
        )
        .chrome_layout(&painter.font_system, gutter)
    };
    let backing = painter.surface_alpha.pack_premultiplied(
        palette::Srgb::new(0, 0, 0),
        painter.surface_alpha.bg_alpha(),
    );
    let (_, next_redraw) = paint_background(
        painter.background.as_mut(),
        buffer,
        width,
        height,
        backing,
        painter.surface_alpha,
        now,
    );
    PaintedFrame {
        ime_anchor: None,
        #[cfg(feature = "window")]
        consent_geometry: ConsentGeometry::from_layout(
            &chrome_layout,
            (width as f32, height as f32),
        ),
        #[cfg(any(feature = "window", test))]
        gutter_px: chrome_layout.gutter_px,
        #[cfg(any(feature = "window", test))]
        dialog_painted: false,
        next_redraw,
    }
}

struct WindowChromeState<'a> {
    width: usize,
    height: usize,
    surface: (f32, f32),
    tab_sampled_at: Instant,
    elapsed: Duration,
    window_backing: u32,
    has_wallpaper: bool,
    background_deadline: Option<Instant>,
    gutter: u32,
    chrome_layout: FrameLayout,
    card_style: CardStyle,
    consent_geometry: ConsentGeometry,
    resolved_chrome: renderer41::ResolvedChrome<'a, (f32, Option<usize>)>,
    tab_bar: Option<TabBarPlan>,
    tab_spark_animates: bool,
    bell: Option<palette::Srgba<u8>>,
}

#[allow(clippy::too_many_arguments)]
fn begin_window_paint<'a>(
    buffer: &mut [u32],
    size: (u32, u32),
    font_system: &mut FontSystem,
    background: Option<&mut CachedBackground>,
    bell_started: &mut Option<Instant>,
    app_started: Instant,
    gutter_enabled: bool,
    surface_alpha: SurfaceAlpha,
    focused_snap: &'a TermSnapshot,
    focused_frozen: bool,
    focused_editor: Option<&'a command_data41::CommandLineView>,
    overlays: &'a ResolvedOverlays<'a>,
    chrome: &StartupChrome<'a>,
) -> WindowChromeState<'a> {
    let width = size.0.max(1) as usize;
    let height = size.1.max(1) as usize;
    let surface = (width as f32, height as f32);
    let tab_sampled_at = chrome.sampled_at.unwrap_or_else(Instant::now);
    let elapsed = tab_sampled_at.saturating_duration_since(app_started);

    let base = renderer41::paint::background_paint(
        renderer41::paint::terminal_base_paint(focused_snap),
        surface_alpha.bg_alpha(),
        false,
    );
    let window_backing = surface_alpha.pack_premultiplied(base.color, base.alpha);
    let (has_wallpaper, background_deadline) = paint_background(
        background,
        buffer,
        width,
        height,
        window_backing,
        surface_alpha,
        tab_sampled_at,
    );

    let gutter = if gutter_enabled {
        renderer41::compute_gutter_width(font_system.cell_width())
    } else {
        0
    };
    let chrome_layout =
        FrameLayout::new(font_system, gutter, !chrome.frame.tabs.is_empty(), size.1)
            .chrome_layout(font_system, gutter);
    let card_style = CardStyle::new(&focused_snap.palette, chrome_layout.cell_h);
    let consent_geometry = ConsentGeometry::from_layout(&chrome_layout, surface);
    let resolved_chrome = overlays.resolve_chrome(
        focused_snap,
        focused_frozen,
        chrome.frame.tab_menu,
        chrome.frame.gutter_popup,
        focused_editor,
    );
    let tab_bar = (chrome_layout.tab_bar_h > 0.0).then(|| {
        build_tab_bar_plan(
            chrome.frame.tabs,
            &focused_snap.palette,
            chrome.frame.new_tab_text.clone(),
            chrome.frame.hovered_button,
            chrome.frame.maximized,
            surface.0,
            font_system,
        )
    });
    let tab_spark_animates = tab_bar
        .as_ref()
        .is_some_and(|plan| plan.spark_animates(surface, chrome_layout.tab_bar_h));
    let bell = bell_started.and_then(|start| {
        bell_flash_alpha(tab_sampled_at.saturating_duration_since(start))
            .map(|alpha| bell_color(focused_snap, alpha))
    });
    if bell.is_none() {
        *bell_started = None;
    }

    WindowChromeState {
        width,
        height,
        surface,
        tab_sampled_at,
        elapsed,
        window_backing,
        has_wallpaper,
        background_deadline,
        gutter,
        chrome_layout,
        card_style,
        consent_geometry,
        resolved_chrome,
        tab_bar,
        tab_spark_animates,
        bell,
    }
}

struct WindowOverlays {
    tab_menu: Option<Overlay>,
    gutter_popup: Option<Overlay>,
    toast: Option<Overlay>,
    dialog: Option<Overlay>,
    ime_anchor: Option<ImeAnchor>,
}

#[allow(clippy::too_many_arguments)]
fn build_window_overlays(
    resolved_chrome: &renderer41::ResolvedChrome<'_, (f32, Option<usize>)>,
    chrome_layout: &FrameLayout,
    card_style: &CardStyle,
    consent_geometry: ConsentGeometry,
    surface: (f32, f32),
    overlays: &ResolvedOverlays<'_>,
    focused_ime_anchor: Option<ImeAnchor>,
    font_system: &mut FontSystem,
) -> WindowOverlays {
    let tab_menu = resolved_chrome.tab_menu.map(|(x, hovered)| {
        renderer41::TabMenuLayout::new(x, consent_geometry.cell, chrome_layout.tab_bar_h, surface)
            .to_overlay(hovered, card_style, font_system)
    });
    let gutter_popup = resolved_chrome
        .gutter_popup
        .filter(|_| chrome_layout.gutter_px > 0.0)
        .map(|popup| {
            renderer41::GutterPopupLayout::new(
                popup,
                consent_geometry.cell,
                chrome_layout.tab_bar_h,
                chrome_layout.gutter_px,
                surface,
            )
            .to_overlay(card_style, font_system)
        });
    let toast = overlays.toast.map(|toast| {
        renderer41::overlay::toast(toast, chrome_layout, card_style, surface, font_system)
    });
    let dialog = overlays.dialog_overlay(chrome_layout, card_style, surface, font_system);
    let ime_anchor = overlays.ime_anchor(
        dialog.as_ref().and_then(|dialog| dialog.ime_anchor),
        focused_ime_anchor,
    );
    WindowOverlays {
        tab_menu,
        gutter_popup,
        toast,
        dialog,
        ime_anchor,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_window_overlays(
    overlay_painter: &mut OverlayPainter<'_>,
    chrome_layout: &FrameLayout,
    card_style: &CardStyle,
    tab_bar: Option<&TabBarPlan>,
    bell: Option<palette::Srgba<u8>>,
    single_pane: bool,
    elapsed: Duration,
    show_tab_tooltip: bool,
    hovered_image_tooltip: Option<(Overlay, FrameLayout)>,
    overlays: WindowOverlays,
) {
    let width = overlay_painter.surface.width;
    let height = overlay_painter.surface.height;
    if let Some(plan) = tab_bar {
        paint_tab_bar_layer(
            overlay_painter,
            plan,
            chrome_layout.tab_bar_h,
            elapsed,
            false,
        );
        if single_pane && let Some(bell) = bell {
            fill_rect_rgba(
                overlay_painter.surface.pixels,
                width,
                height,
                rect_i32(0.0, 0.0, width as f32, chrome_layout.tab_bar_h),
                bell.color,
                bell.alpha,
                overlay_painter.surface.surface_alpha,
            );
        }
        if plan.dragged_tab.is_some() {
            paint_tab_bar_layer(
                overlay_painter,
                plan,
                chrome_layout.tab_bar_h,
                elapsed,
                true,
            );
        }
    }
    if let Some(menu) = overlays.tab_menu {
        overlay_painter.paint(menu, chrome_layout);
    }
    if show_tab_tooltip && let Some(tooltip) = tab_bar.and_then(|plan| plan.tooltip.as_ref()) {
        paint_planned_tab_tooltip(
            overlay_painter,
            tooltip,
            chrome_layout.tab_bar_h,
            card_style,
        );
    }
    if let Some((tooltip, tooltip_layout)) = hovered_image_tooltip {
        overlay_painter.paint(tooltip, &tooltip_layout);
    }
    if let Some(popup) = overlays.gutter_popup {
        overlay_painter.paint(popup, chrome_layout);
    }
    if let Some(toast) = overlays.toast {
        overlay_painter.paint(toast, chrome_layout);
    }
    if let Some(dialog) = overlays.dialog {
        overlay_painter.paint(dialog, chrome_layout);
    }
}

fn paint_pane_local_overlays(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    pane_pixels: &mut [u32],
    (pane_w, pane_h): (usize, usize),
    surface_alpha: SurfaceAlpha,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    layout: &FrameLayout,
    card_style: &CardStyle,
    preedit: Option<&renderer41::PreeditState>,
    completion_editor: Option<&command_data41::CommandLineView>,
) -> Option<ImeAnchor> {
    let terminal_overlay =
        renderer41::overlay::terminal_overlay(snap, layout, pane_w as f32, preedit, font_system);
    let ime_anchor = terminal_overlay.ime_anchor;

    let mut terminal_ghost = Vec::new();
    let completion = completion_editor.map_or_else(Vec::new, |editor| {
        let mut paint = renderer41::overlay::command_completion(
            snap,
            rows,
            editor,
            layout,
            card_style,
            font_system,
        );
        let ghosts = paint
            .iter()
            .take_while(|paint| matches!(paint, CompletionPaint::Label { ghost: true, .. }))
            .count();
        terminal_ghost.extend(paint.drain(..ghosts).filter_map(|paint| match paint {
            CompletionPaint::Label { label, .. } => Some(label),
            CompletionPaint::Rects(_) => None,
        }));
        paint
    });

    let mut local_overlay = OverlayPainter::with_alpha(
        font_system,
        glyph_cache,
        pane_pixels,
        (pane_w, pane_h),
        surface_alpha,
    );
    local_overlay.paint(terminal_overlay, layout);
    for label in terminal_ghost {
        local_overlay.paint_label(label, layout, None);
    }
    local_overlay.paint_command_editor(completion, layout);
    ime_anchor
}

#[allow(clippy::too_many_arguments)]
fn finish_window_paint(
    window: WindowChromeState<'_>,
    buffer: &mut [u32],
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    surface_alpha: SurfaceAlpha,
    focused_snap: &TermSnapshot,
    dividers: &[PaneDivider],
    single_pane: bool,
    overlays: &ResolvedOverlays<'_>,
    focused_ime_anchor: Option<ImeAnchor>,
    hovered_image_tooltip: Option<(Overlay, FrameLayout)>,
    pane_deadline: Option<Instant>,
) -> PaintedFrame {
    let WindowChromeState {
        width,
        height,
        surface,
        tab_sampled_at,
        elapsed,
        background_deadline,
        chrome_layout,
        card_style,
        consent_geometry,
        resolved_chrome,
        tab_bar,
        tab_spark_animates,
        bell,
        ..
    } = window;

    let divider_rgb = divider_color(&focused_snap.palette);
    let divider_alpha = surface_alpha.bg_alpha();
    for divider in dividers {
        fill_rect_replace_rgba(
            buffer,
            width,
            height,
            rect_i32(
                divider.rect.x as f32,
                divider.rect.y as f32,
                divider.rect.width as f32,
                divider.rect.height as f32,
            ),
            divider_rgb,
            divider_alpha,
            surface_alpha,
        );
    }

    let built = build_window_overlays(
        &resolved_chrome,
        &chrome_layout,
        &card_style,
        consent_geometry,
        surface,
        overlays,
        focused_ime_anchor,
        font_system,
    );
    let ime_anchor = built.ime_anchor;

    let mut overlay_painter = OverlayPainter::with_alpha(
        font_system,
        glyph_cache,
        buffer,
        (width, height),
        surface_alpha,
    );
    paint_window_overlays(
        &mut overlay_painter,
        &chrome_layout,
        &card_style,
        tab_bar.as_ref(),
        bell,
        single_pane,
        elapsed,
        resolved_chrome.show_tab_tooltip,
        hovered_image_tooltip,
        built,
    );

    let bell_deadline = bell.map(|_| tab_sampled_at + Duration::from_millis(16));
    let spark_deadline = tab_spark_animates
        .then(|| tab_sampled_at + duration_until_next_phase(elapsed, TAB_SPARK_INTERVAL));
    PaintedFrame {
        ime_anchor,
        #[cfg(feature = "window")]
        consent_geometry,
        #[cfg(any(feature = "window", test))]
        gutter_px: chrome_layout.gutter_px,
        #[cfg(any(feature = "window", test))]
        dialog_painted: true,
        next_redraw: pane_deadline
            .into_iter()
            .chain(spark_deadline)
            .chain(background_deadline)
            .chain(bell_deadline)
            .min(),
    }
}

#[cfg(test)]
pub(super) fn paint_overlay_scene_for_test(
    painter: &mut OverlayPainter<'_>,
    snap: &TermSnapshot,
    layout: &FrameLayout,
    chrome: FrameChrome<'_>,
    overlays: &Overlays,
) -> Option<ImeAnchor> {
    let width = painter.surface.width;
    let height = painter.surface.height;
    let surface = (width as f32, height as f32);
    let resolved = overlays.resolve();
    let chrome_layout = layout.chrome_layout(painter.font_system, layout.gutter_px as u32);
    let card_style = CardStyle::new(&snap.palette, chrome_layout.cell_h);
    let consent_geometry = ConsentGeometry::from_layout(&chrome_layout, surface);
    let resolved_chrome = resolved.resolve_chrome(
        snap,
        false,
        chrome.tab_menu,
        chrome.gutter_popup,
        chrome.command_editor,
    );
    let tab_bar = (chrome_layout.tab_bar_h > 0.0 && !chrome.tabs.is_empty()).then(|| {
        build_tab_bar_plan(
            chrome.tabs,
            &snap.palette,
            chrome.new_tab_text,
            chrome.hovered_button,
            chrome.maximized,
            surface.0,
            painter.font_system,
        )
    });
    let focused_ime_anchor = paint_pane_local_overlays(
        painter.font_system,
        painter.glyph_cache,
        painter.surface.pixels,
        (width, height),
        painter.surface.surface_alpha,
        snap,
        &snap.rows,
        layout,
        &card_style,
        resolved.terminal_preedit(),
        resolved_chrome.completion_editor,
    );
    let built = build_window_overlays(
        &resolved_chrome,
        &chrome_layout,
        &card_style,
        consent_geometry,
        surface,
        &resolved,
        focused_ime_anchor,
        painter.font_system,
    );
    let ime_anchor = built.ime_anchor;
    paint_window_overlays(
        painter,
        &chrome_layout,
        &card_style,
        tab_bar.as_ref(),
        None,
        true,
        Duration::ZERO,
        resolved_chrome.show_tab_tooltip,
        None,
        built,
    );
    ime_anchor
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_prepared_single_pane(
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
    mut background: Option<&mut CachedBackground>,
    bell_started: &mut Option<Instant>,
    overlays: &ResolvedOverlays<'_>,
    chrome: StartupChrome<'_>,
) -> PaintedFrame {
    let snap = frame.snap;
    let tab_bar_h = if chrome.frame.tabs.is_empty() {
        0
    } else {
        tab_bar_height(font_system.cell_height())
    };
    let pane_rect = ViewRect::new(0, tab_bar_h, size.0, size.1.saturating_sub(tab_bar_h));
    let window = begin_window_paint(
        buffer,
        size,
        font_system,
        background.as_deref_mut(),
        bell_started,
        app_started,
        gutter_enabled,
        surface_alpha,
        snap,
        mode.is_frozen(),
        chrome.frame.command_editor,
        overlays,
        &chrome,
    );
    let mut scratch = Vec::new();
    let (ime_anchor, image_tooltip) = paint_pane_surface(
        buffer,
        (window.width, window.height),
        pane_rect,
        true,
        font_system,
        glyph_cache,
        background.as_deref(),
        &mut scratch,
        terminal,
        rows,
        &frame,
        window.gutter,
        window.has_wallpaper,
        window.window_backing,
        0,
        surface_alpha,
        overlays,
        window.resolved_chrome.command_editor,
        window.resolved_chrome.image_tooltip_pointer,
        window.resolved_chrome.completion_editor,
        &window.card_style,
        window.bell,
    );
    finish_window_paint(
        window,
        buffer,
        font_system,
        glyph_cache,
        surface_alpha,
        snap,
        &[],
        true,
        overlays,
        ime_anchor,
        image_tooltip,
        None,
    )
}

fn draw_panes(
    painter: &mut Painter,
    buffer: &mut [u32],
    size: (u32, u32),
    split: SplitFrame<'_>,
    overlays: &ResolvedOverlays<'_>,
    chrome: StartupChrome<'_>,
) -> PaintedFrame {
    let active_views: HashSet<ViewId> = split.panes.iter().map(|pane| pane.view_id).collect();
    painter
        .pane_caches
        .retain(|view_id, _| active_views.contains(view_id));

    // Flush stale downloaded-glyph rasters once no visible pane carries DRCS
    // definitions.
    if painter
        .drcs_glyphs
        .as_ref()
        .is_some_and(|glyphs| !glyphs.is_empty())
        && split
            .panes
            .iter()
            .all(|pane| pane.terminal.snapshot.drcs_glyphs.is_empty())
    {
        painter.glyph_cache.clear_downloaded();
        painter.drcs_glyphs = None;
    }

    let focused_pane = split
        .panes
        .iter()
        .find(|pane| pane.focused)
        .unwrap_or(&split.panes[0]);
    let focused_snap = focused_pane.terminal.snapshot;
    let window = begin_window_paint(
        buffer,
        size,
        &mut painter.font_system,
        painter.background.as_mut(),
        &mut painter.bell_started,
        painter.app_started,
        painter.gutter_enabled,
        painter.surface_alpha,
        focused_snap,
        focused_pane.terminal.mode.is_frozen(),
        focused_pane.command_editor.or(chrome.frame.command_editor),
        overlays,
        &chrome,
    );

    let dim_alpha = if split.panes.len() > 1 {
        inactive_pane_dim_alpha(split.inactive_dim)
    } else {
        0
    };

    let mut pane_deadline: Option<Instant> = None;
    let mut focused_ime_anchor: Option<ImeAnchor> = None;
    let mut hovered_image_tooltip: Option<(Overlay, FrameLayout)> = None;

    for pane in split.panes {
        let pane_editor = if pane.focused {
            pane.command_editor.or(chrome.frame.command_editor)
        } else {
            pane.command_editor
        };
        let pane_chrome = overlays.resolve_chrome(
            pane.terminal.snapshot,
            pane.terminal.mode.is_frozen(),
            chrome.frame.tab_menu,
            chrome.frame.gutter_popup,
            pane_editor,
        );
        let pane_completion_editor = if pane.focused {
            pane_chrome.completion_editor
        } else {
            None
        };
        let output = paint_single_pane(
            painter,
            buffer,
            (window.width, window.height),
            pane,
            window.gutter,
            window.has_wallpaper,
            window.window_backing,
            dim_alpha,
            overlays,
            pane_chrome.command_editor,
            pane_chrome.image_tooltip_pointer,
            pane_completion_editor,
            &window.card_style,
            window.bell,
        );
        pane_deadline = pane_deadline.into_iter().chain(output.next_redraw).min();
        if pane.focused {
            focused_ime_anchor = output.ime_anchor;
        }
        if hovered_image_tooltip.is_none() {
            hovered_image_tooltip = output.image_tooltip;
        }
    }

    finish_window_paint(
        window,
        buffer,
        &mut painter.font_system,
        &mut painter.glyph_cache,
        painter.surface_alpha,
        focused_snap,
        split.dividers,
        split.panes.len() == 1,
        overlays,
        focused_ime_anchor,
        hovered_image_tooltip,
        pane_deadline,
    )
}

struct PanePaintOutput {
    ime_anchor: Option<ImeAnchor>,
    image_tooltip: Option<(Overlay, FrameLayout)>,
    next_redraw: Option<Instant>,
}

#[allow(clippy::too_many_arguments)]
fn paint_single_pane(
    painter: &mut Painter,
    buffer: &mut [u32],
    (surface_w, surface_h): (usize, usize),
    pane: &PaneFrame<'_>,
    gutter: u32,
    has_wallpaper: bool,
    window_backing: u32,
    dim_alpha: u8,
    overlays: &ResolvedOverlays<'_>,
    command_editor: Option<&command_data41::CommandLineView>,
    image_tooltip_pointer: Option<(f32, f32)>,
    completion_editor: Option<&command_data41::CommandLineView>,
    card_style: &CardStyle,
    bell: Option<palette::Srgba<u8>>,
) -> PanePaintOutput {
    let pane_x = pane.rect.x as usize;
    let pane_y = pane.rect.y as usize;
    let pane_w = (pane.rect.width as usize).min(surface_w.saturating_sub(pane_x));
    let pane_h = (pane.rect.height as usize).min(surface_h.saturating_sub(pane_y));
    if pane_w == 0 || pane_h == 0 {
        return PanePaintOutput {
            ime_anchor: None,
            image_tooltip: None,
            next_redraw: None,
        };
    }

    let pane_terminal = TerminalFrame {
        view_id: pane.view_id,
        ..pane.terminal
    };
    let snap = pane_terminal.snapshot;

    let cache = painter.pane_caches.entry(pane.view_id).or_default();
    let mut frame = cache.prepare_frame(&pane_terminal, painter.app_started);
    if !pane.focused {
        frame.cursor_blink_off = false;
    }
    let rows = cache.rows.rows();
    let next_redraw = (!pane_terminal.mode.is_frozen())
        .then(|| {
            pane_redraw_deadline(
                pane.focused,
                &frame,
                rows,
                &mut cache.row_blinks,
                painter.app_started,
                pane_terminal.blink_sampled_at,
            )
        })
        .flatten();

    // Track DRCS definitions per pane for row-shaping invalidation, and only
    // flush the shared downloaded-glyph raster cache when switching to a
    // different non-empty downloaded font map.
    if !cache.drcs_glyphs.as_ref().is_some_and(|glyphs| {
        Arc::ptr_eq(glyphs, &snap.drcs_glyphs) || (glyphs.is_empty() && snap.drcs_glyphs.is_empty())
    }) {
        cache.paint.shaped.clear();
        cache.drcs_glyphs = Some(snap.drcs_glyphs.clone());
    }
    if !snap.drcs_glyphs.is_empty()
        && !painter
            .drcs_glyphs
            .as_ref()
            .is_some_and(|glyphs| Arc::ptr_eq(glyphs, &snap.drcs_glyphs))
    {
        painter.glyph_cache.clear_downloaded();
        painter.drcs_glyphs = Some(snap.drcs_glyphs.clone());
    }

    let (ime_anchor, image_tooltip) = paint_pane_surface(
        buffer,
        (surface_w, surface_h),
        pane.rect,
        pane.focused,
        &mut painter.font_system,
        &mut painter.glyph_cache,
        painter.background.as_ref(),
        &mut painter.pane_scratch,
        &mut cache.paint,
        rows,
        &frame,
        gutter,
        has_wallpaper,
        window_backing,
        dim_alpha,
        painter.surface_alpha,
        overlays,
        command_editor,
        image_tooltip_pointer,
        completion_editor,
        card_style,
        bell,
    );

    PanePaintOutput {
        ime_anchor,
        image_tooltip,
        next_redraw,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_pane_surface(
    buffer: &mut [u32],
    (surface_w, surface_h): (usize, usize),
    pane_rect: ViewRect,
    focused: bool,
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    background: Option<&CachedBackground>,
    pane_scratch: &mut Vec<u32>,
    paint_cache: &mut TerminalPaintCache,
    rows: &[Arc<RowSnapshot>],
    frame: &StartupFrame<'_>,
    gutter: u32,
    has_wallpaper: bool,
    window_backing: u32,
    dim_alpha: u8,
    surface_alpha: SurfaceAlpha,
    overlays: &ResolvedOverlays<'_>,
    command_editor: Option<&command_data41::CommandLineView>,
    image_tooltip_pointer: Option<(f32, f32)>,
    completion_editor: Option<&command_data41::CommandLineView>,
    card_style: &CardStyle,
    bell: Option<palette::Srgba<u8>>,
) -> (Option<ImeAnchor>, Option<(Overlay, FrameLayout)>) {
    let pane_x = pane_rect.x as usize;
    let pane_y = pane_rect.y as usize;
    let pane_w = (pane_rect.width as usize).min(surface_w.saturating_sub(pane_x));
    let pane_h = (pane_rect.height as usize).min(surface_h.saturating_sub(pane_y));
    if pane_w == 0 || pane_h == 0 {
        return (None, None);
    }

    let snap = frame.snap;
    let pane_base = renderer41::paint::background_paint(
        renderer41::paint::terminal_base_paint(snap),
        surface_alpha.bg_alpha(),
        false,
    );
    let pane_backing = surface_alpha.pack_premultiplied(pane_base.color, pane_base.alpha);
    // Full-width panes (all single-pane frames and horizontal splits) occupy a
    // contiguous subslice of the output buffer, so paint into it directly with
    // zero scratch allocation or copy.
    let direct = pane_x == 0 && pane_w == surface_w;
    let pane_pixels: &mut [u32] = if direct {
        let start = pane_y * surface_w;
        let slice = &mut buffer[start..start + pane_w * pane_h];
        if pane_backing != window_backing {
            if has_wallpaper {
                paint_background_rect(
                    background,
                    slice,
                    (surface_w, surface_h),
                    (pane_x, pane_y, pane_w, pane_h),
                    pane_backing,
                    surface_alpha,
                );
            } else {
                slice.fill(pane_backing);
            }
        }
        slice
    } else {
        pane_scratch.resize(pane_w * pane_h, 0);
        if has_wallpaper {
            if pane_backing == window_backing {
                copy_rect_from_surface(
                    buffer,
                    surface_w,
                    pane_scratch,
                    (pane_x, pane_y, pane_w, pane_h),
                );
            } else {
                paint_background_rect(
                    background,
                    pane_scratch,
                    (surface_w, surface_h),
                    (pane_x, pane_y, pane_w, pane_h),
                    pane_backing,
                    surface_alpha,
                );
            }
        } else {
            pane_scratch.fill(pane_backing);
        }
        pane_scratch
    };

    let mut layout = FrameLayout::for_snapshot(font_system, gutter, false, pane_h as u32, snap);
    layout.block_y_offset = frame.block_y_offset_rows as f32 * layout.cell_h;
    let mut ordered_images: Vec<_> = frame.visible_images.iter().collect();
    let ordered = order_image_layers(&mut ordered_images, &layout);
    let image_clip = layout.terminal_image_clip(snap, pane_w as f32, pane_h as f32);

    let mut deep_image_rects = Vec::new();
    images::paint_images(
        &mut paint_cache.images,
        pane_pixels,
        pane_w,
        pane_h,
        ordered.behind_background,
        &layout,
        image_clip,
        (!has_wallpaper).then_some(&mut deep_image_rects),
        surface_alpha,
    );
    let deep_image_coverage = ImageCoverage::new(deep_image_rects);

    let cursor = terminal_cursor(snap, command_editor, frame.cursor_blink_off)
        .map(|cursor| rows::VisibleCursor::new(snap, cursor));
    let row_paint = RowPaint {
        snap,
        rows,
        layout: &layout,
        width: pane_w,
        height: pane_h,
        has_wallpaper,
        surface_alpha,
    };
    rows::paint_backgrounds(
        pane_pixels,
        &row_paint,
        cursor.as_ref(),
        &deep_image_coverage,
    );
    if layout.gutter_px > 0.0 {
        paint_gutter_markers(
            pane_pixels,
            pane_w,
            pane_h,
            snap,
            rows,
            &layout,
            surface_alpha,
        );
    }
    images::paint_images(
        &mut paint_cache.images,
        pane_pixels,
        pane_w,
        pane_h,
        ordered.between_background_and_text,
        &layout,
        image_clip,
        None,
        surface_alpha,
    );
    rows::paint_content(
        pane_pixels,
        &row_paint,
        cursor.as_ref(),
        font_system,
        glyph_cache,
        &mut paint_cache.shaped,
        frame.blink_off,
        frame.rapid_blink_off,
    );
    rows::paint_cursor_overlay(pane_pixels, &row_paint, cursor.as_ref());
    images::paint_images(
        &mut paint_cache.images,
        pane_pixels,
        pane_w,
        pane_h,
        ordered.above_text,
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
            pane_pixels,
            pane_w,
            pane_h,
            &layout,
            surface_alpha,
        );
    }

    if focused && let Some(bell) = bell {
        fill_rect_rgba(
            pane_pixels,
            pane_w,
            pane_h,
            rect_i32(0.0, 0.0, pane_w as f32, pane_h as f32),
            bell.color,
            bell.alpha,
            surface_alpha,
        );
    }

    let preedit = if focused {
        overlays.terminal_preedit()
    } else {
        None
    };
    let ime_anchor = paint_pane_local_overlays(
        font_system,
        glyph_cache,
        pane_pixels,
        (pane_w, pane_h),
        surface_alpha,
        snap,
        rows,
        &layout,
        card_style,
        preedit,
        completion_editor,
    )
    .map(|(x, y, w, h)| (x + pane_x as f32, y + pane_y as f32, w, h));

    let image_tooltip = image_tooltip_pointer.and_then(|(px, py)| {
        if !pane_rect.contains_point(f64::from(px), f64::from(py)) {
            return None;
        }
        let local_ptr = (px - pane_x as f32, py - pane_y as f32);
        let mut tooltip = renderer41::overlay::image_tooltip(
            frame.visible_images,
            local_ptr,
            &layout,
            &snap.palette,
            (pane_w as f32, pane_h as f32),
            image_clip,
            font_system,
        )?;
        tooltip.translate(pane_x as f32, pane_y as f32);
        Some((tooltip, layout))
    });

    if !focused && dim_alpha > 0 {
        fill_rect_rgba(
            pane_pixels,
            pane_w,
            pane_h,
            rect_i32(0.0, 0.0, pane_w as f32, pane_h as f32),
            palette::Srgb::new(0, 0, 0),
            dim_alpha,
            surface_alpha,
        );
    }

    if !direct {
        blit_rect_to_surface(
            pane_scratch,
            buffer,
            surface_w,
            (pane_x, pane_y, pane_w, pane_h),
        );
    }

    (ime_anchor, image_tooltip)
}

fn pane_redraw_deadline(
    focused: bool,
    frame: &StartupFrame<'_>,
    rows: &[Arc<terminal41::RowSnapshot>],
    row_blinks: &mut [Option<CellAttrs>],
    started: Instant,
    frame_time: Instant,
) -> Option<Instant> {
    if focused {
        return next_startup_redraw_deadline(frame, rows, row_blinks, started, frame_time);
    }
    let elapsed = frame_time.duration_since(started);
    let text_blink = visible_blink_attrs(frame.snap, rows, row_blinks);
    next_text_blink_deadline(frame_time, elapsed, text_blink)
        .into_iter()
        .chain(
            frame
                .visible_images
                .iter()
                .filter_map(|image| image.next_frame_in)
                .map(|delay| frame_time + delay),
        )
        .min()
}

fn copy_rect_from_surface(
    surface: &[u32],
    surface_w: usize,
    dst: &mut [u32],
    (x, y, w, h): (usize, usize, usize, usize),
) {
    for row in 0..h {
        let src_start = (y + row) * surface_w + x;
        let dst_start = row * w;
        dst[dst_start..dst_start + w].copy_from_slice(&surface[src_start..src_start + w]);
    }
}

fn blit_rect_to_surface(
    src: &[u32],
    surface: &mut [u32],
    surface_w: usize,
    (x, y, w, h): (usize, usize, usize, usize),
) {
    for row in 0..h {
        let src_start = row * w;
        let dst_start = (y + row) * surface_w + x;
        surface[dst_start..dst_start + w].copy_from_slice(&src[src_start..src_start + w]);
    }
}

#[cfg(test)]
mod tests {
    use font41::FontSystem;
    use palette::Srgb;
    use renderer41::frame_state::PaneDivider;
    use renderer41::frame_state::TerminalFrameMode;
    use terminal41::TermSnapshot;

    use super::*;

    fn colored_snapshot(
        cols: u32,
        rows: u32,
        bg: Srgb<u8>,
    ) -> TermSnapshot {
        let mut snap =
            super::super::tests::test_snapshot(cols, rows, &(0..rows).collect::<Vec<_>>());
        Arc::make_mut(&mut snap.palette).bg = bg;
        for row in &mut snap.rows {
            let row = Arc::make_mut(row);
            row.bg.fill(bg);
        }
        snap
    }

    #[test]
    fn split_paints_independent_panes_divider_and_inactive_dimming() {
        let now = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
        let cell_w = painter.fonts().cell_width();
        let cell_h = painter.fonts().cell_height();
        let pane_w = 4 * cell_w;
        let pane_h = 2 * cell_h;
        let divider_w = 2;
        let width = pane_w * 2 + divider_w;
        let height = pane_h;

        let left_bg = Srgb::new(20, 40, 80);
        let right_bg = Srgb::new(80, 120, 160);
        let left_snap = colored_snapshot(4, 2, left_bg);
        let right_snap = colored_snapshot(4, 2, right_bg);

        let panes = [
            PaneFrame {
                view_id: ViewId(1),
                rect: ViewRect::new(0, 0, pane_w, pane_h),
                focused: true,
                terminal: TerminalFrame {
                    view_id: ViewId(1),
                    snapshot: &left_snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: now,
                    selection: None,
                    hovered_link: None,
                },
                command_editor: None,
            },
            PaneFrame {
                view_id: ViewId(2),
                rect: ViewRect::new(pane_w + divider_w, 0, pane_w, pane_h),
                focused: false,
                terminal: TerminalFrame {
                    view_id: ViewId(2),
                    snapshot: &right_snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: now,
                    selection: None,
                    hovered_link: None,
                },
                command_editor: None,
            },
        ];
        let dividers = [PaneDivider {
            rect: ViewRect::new(pane_w, 0, divider_w, pane_h),
        }];

        let mut pixels = vec![0; (width * height) as usize];
        painter
            .paint_split(
                &mut pixels,
                width,
                height,
                SplitFrame {
                    panes: &panes,
                    dividers: &dividers,
                    inactive_dim: 0.5,
                },
                FrameChrome::default(),
                &Overlays::default(),
                now,
            )
            .unwrap();

        let w = width as usize;
        let left_pixel = pixels[w + 1];
        let divider_pixel = pixels[w + pane_w as usize];
        let right_pixel = pixels[w + (pane_w + divider_w + 1) as usize];

        let expected_left = ((u32::from(left_bg.red)) << 16)
            | ((u32::from(left_bg.green)) << 8)
            | u32::from(left_bg.blue);
        assert_eq!(left_pixel, expected_left);

        let expected_div = divider_color(&left_snap.palette);
        let expected_div_px = ((u32::from(expected_div.red)) << 16)
            | ((u32::from(expected_div.green)) << 8)
            | u32::from(expected_div.blue);
        assert_eq!(divider_pixel, expected_div_px);

        // Unfocused right pane is dimmed toward black (roughly halved
        // channels).
        let right_r = (right_pixel >> 16) & 0xff;
        let right_g = (right_pixel >> 8) & 0xff;
        let right_b = right_pixel & 0xff;
        assert!(right_r < u32::from(right_bg.red) && right_r > 20);
        assert!(right_g < u32::from(right_bg.green) && right_g > 40);
        assert!(right_b < u32::from(right_bg.blue) && right_b > 60);

        // Each pane retains its own cache entry keyed by ViewId.
        assert_eq!(painter.pane_caches.len(), 2);
    }

    #[test]
    fn closing_a_pane_prunes_its_cache_and_translates_ime_anchor() {
        let now = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
        let cell_w = painter.fonts().cell_width();
        let cell_h = painter.fonts().cell_height();
        let pane_w = 4 * cell_w;
        let pane_h = 2 * cell_h;
        let divider_h = 2;
        let width = pane_w;
        let height = pane_h * 2 + divider_h;

        let top_snap = colored_snapshot(4, 2, Srgb::new(10, 10, 10));
        let mut bottom_snap = colored_snapshot(4, 2, Srgb::new(30, 30, 30));
        bottom_snap.cursor = Some((0, 1));
        bottom_snap.input_caret = Some((0, 1));

        let panes = [
            PaneFrame {
                view_id: ViewId(10),
                rect: ViewRect::new(0, 0, pane_w, pane_h),
                focused: false,
                terminal: TerminalFrame {
                    view_id: ViewId(10),
                    snapshot: &top_snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: now,
                    selection: None,
                    hovered_link: None,
                },
                command_editor: None,
            },
            PaneFrame {
                view_id: ViewId(20),
                rect: ViewRect::new(0, pane_h + divider_h, pane_w, pane_h),
                focused: true,
                terminal: TerminalFrame {
                    view_id: ViewId(20),
                    snapshot: &bottom_snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: now,
                    selection: None,
                    hovered_link: None,
                },
                command_editor: None,
            },
        ];
        let dividers = [PaneDivider {
            rect: ViewRect::new(0, pane_h, pane_w, divider_h),
        }];
        let mut pixels = vec![0; (width * height) as usize];
        let result = painter
            .paint_split(
                &mut pixels,
                width,
                height,
                SplitFrame {
                    panes: &panes,
                    dividers: &dividers,
                    inactive_dim: 0.0,
                },
                FrameChrome::default(),
                &Overlays::default(),
                now,
            )
            .unwrap();
        let anchor = result.ime_anchor.expect("focused bottom pane IME anchor");
        assert!(anchor.1 >= (pane_h + divider_h) as f32);
        assert_eq!(painter.pane_caches.len(), 2);

        // Returning to a single full-window pane prunes the closed pane's cache
        // while keeping the surviving pane's cache warm.
        let single = [PaneFrame {
            view_id: ViewId(20),
            rect: ViewRect::new(0, 0, width, height),
            focused: true,
            terminal: TerminalFrame {
                view_id: ViewId(20),
                snapshot: &bottom_snap,
                images: &[],
                mode: TerminalFrameMode::Live,
                blink_sampled_at: now,
                selection: None,
                hovered_link: None,
            },
            command_editor: None,
        }];
        painter
            .paint_split(
                &mut pixels,
                width,
                height,
                SplitFrame {
                    panes: &single,
                    dividers: &[],
                    inactive_dim: 0.0,
                },
                FrameChrome::default(),
                &Overlays::default(),
                now,
            )
            .unwrap();
        assert_eq!(painter.pane_caches.len(), 1);
        assert!(painter.pane_caches.contains_key(&ViewId(20)));
    }

    #[test]
    fn empty_split_marks_dialog_not_painted() {
        let now = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
        let mut pixels = vec![0; 64 * 64];
        let painted = painter.draw_split(
            &mut pixels,
            (64, 64),
            SplitFrame {
                panes: &[],
                dividers: &[],
                inactive_dim: 0.0,
            },
            &Overlays::default().resolve(),
            StartupChrome {
                sampled_at: Some(now),
                frame: FrameChrome::default(),
            },
        );
        assert!(!painted.dialog_painted);
    }

    #[test]
    fn image_tooltip_eligibility_follows_the_hovered_pane_not_the_focused_pane() {
        let now = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
        let snap = colored_snapshot(4, 2, Srgb::new(10, 10, 10));
        let images = [terminal41::VisibleImage {
            image: image41::DecodedImage::single_frame(1, 1, vec![255, 0, 0, 255]),
            name: Some("image.png".into()),
            source_rect: None,
            id: 1,
            placement_order: 0,
            kitty_image_id: None,
            kitty_pixel_revision: None,
            screen_row: 0,
            screen_col: 0,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width: 16,
            display_height: 16,
            frame_index: 0,
            next_frame_in: None,
            z_index: 0,
        }];
        let render = |painter: &mut Painter,
                      left_mode: TerminalFrameMode,
                      right_mode: TerminalFrameMode,
                      pointer: Option<(f32, f32)>| {
            let panes = [
                PaneFrame {
                    view_id: ViewId(1),
                    rect: ViewRect::new(0, 0, 64, 64),
                    focused: true,
                    terminal: TerminalFrame {
                        view_id: ViewId(1),
                        snapshot: &snap,
                        images: &[],
                        mode: left_mode,
                        blink_sampled_at: now,
                        selection: None,
                        hovered_link: None,
                    },
                    command_editor: None,
                },
                PaneFrame {
                    view_id: ViewId(2),
                    rect: ViewRect::new(64, 0, 64, 64),
                    focused: false,
                    terminal: TerminalFrame {
                        view_id: ViewId(2),
                        snapshot: &snap,
                        images: &images,
                        mode: right_mode,
                        blink_sampled_at: now,
                        selection: None,
                        hovered_link: None,
                    },
                    command_editor: None,
                },
            ];
            let mut pixels = vec![0; 128 * 64];
            let overlays = Overlays {
                image_hover_pointer: pointer,
                ..Overlays::default()
            };
            painter
                .paint_split(
                    &mut pixels,
                    128,
                    64,
                    SplitFrame {
                        panes: &panes,
                        dividers: &[],
                        inactive_dim: 0.0,
                    },
                    FrameChrome::default(),
                    &overlays,
                    now,
                )
                .unwrap();
            pixels
        };

        // Frozen unfocused pane suppresses its tooltip even when focused pane
        // is live.
        let frozen = TerminalFrameMode::Frozen {
            refresh_rows: false,
        };
        let without = render(&mut painter, TerminalFrameMode::Live, frozen, None);
        let with = render(
            &mut painter,
            TerminalFrameMode::Live,
            frozen,
            Some((65.0, 1.0)),
        );
        assert_eq!(without, with);

        // Live unfocused pane still shows its tooltip even when focused pane is
        // frozen.
        let without_live = render(&mut painter, frozen, TerminalFrameMode::Live, None);
        let with_live = render(
            &mut painter,
            frozen,
            TerminalFrameMode::Live,
            Some((65.0, 1.0)),
        );
        assert_ne!(without_live, with_live);
    }

    #[cfg(feature = "window")]
    #[test]
    fn multi_pane_consent_geometry_uses_nominal_font_metrics() {
        let now = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
        let cell_w = painter.fonts().cell_width();
        let cell_h = painter.fonts().cell_height();
        let width = 8 * cell_w;
        // Pick a height that is not a multiple of cell_h so fitted row pitch
        // differs.
        let height = 3 * cell_h + 7;
        let snap = colored_snapshot(4, 3, Srgb::new(10, 10, 10));
        let panes = [
            PaneFrame {
                view_id: ViewId(1),
                rect: ViewRect::new(0, 0, 4 * cell_w, height),
                focused: true,
                terminal: TerminalFrame {
                    view_id: ViewId(1),
                    snapshot: &snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: now,
                    selection: None,
                    hovered_link: None,
                },
                command_editor: None,
            },
            PaneFrame {
                view_id: ViewId(2),
                rect: ViewRect::new(4 * cell_w, 0, 4 * cell_w, height),
                focused: false,
                terminal: TerminalFrame {
                    view_id: ViewId(2),
                    snapshot: &snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: now,
                    selection: None,
                    hovered_link: None,
                },
                command_editor: None,
            },
        ];
        let mut pixels = vec![0; (width * height) as usize];
        let painted = painter.draw_split(
            &mut pixels,
            (width, height),
            SplitFrame {
                panes: &panes,
                dividers: &[],
                inactive_dim: 0.0,
            },
            &Overlays::default().resolve(),
            StartupChrome {
                sampled_at: Some(now),
                frame: FrameChrome::default(),
            },
        );
        assert_eq!(
            painted.consent_geometry.cell,
            (cell_w as f32, cell_h as f32)
        );
    }
}

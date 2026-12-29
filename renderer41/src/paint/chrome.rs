//! Shared chrome and overlay painting over a backend-neutral sink.
//!
//! Both `renderer-hw41` and `renderer-sw41` paint the same tab bar, tooltips,
//! modal overlays, command editor popups, and status line chrome. Keeping the
//! shaping, layout, and atlas-completeness logic in one place ensures both
//! backends stay identical while delegating rectangle emission and glyph
//! caching/blitting to each backend's sink.

use std::time::Duration;

use font41::FontSystem;
use font41::GlyphRasterRequest;
use palette::Srgb;
use terminal41::TermSnapshot;

use super::ChromeGlyphInk;
use super::ChromeLabelSpec;
use super::TabBarPlan;
use super::TabTooltip;
use super::chrome_label_raster_request;
use super::dragged_tab_rects;
use super::layout_chrome_label;
use super::shape_chrome_label;
use super::status_line_border_rects;
use super::status_line_chrome_color;
use super::status_line_marker_glyph;
use super::status_line_marker_rect;
use super::tab_bar_rects;
use super::tab_tooltip_layout;
use crate::card::CardPaint;
use crate::card::CardStyle;
use crate::card::card_paint;
use crate::layout::FrameLayout;
use crate::layout::snapshot_row_y_edges;
use crate::overlay::CompletionPaint;
use crate::overlay::Label;
use crate::overlay::Overlay;
use crate::text::GlyphPlacement;
use crate::text::GlyphRaster;
use crate::text::glyph_sampling;
use crate::text::place_overlay_glyph;

/// Blending and edge-rounding rule for chrome rectangles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeRectMode {
    /// Blend translucent or opaque card spans over the existing surface.
    Alpha,
    /// Replace opaque pixels for tab bar rectangles.
    Replace,
    /// Replace opaque pixels snapped by pixel-center spans for status borders.
    ReplacePixelSpan,
}

/// Backend glyph handle paired with its raster metrics.
pub struct CachedGlyph<G> {
    pub glyph: G,
    pub raster: GlyphRaster,
}

/// Outcome of resolving a chrome glyph against a backend cache or atlas.
pub enum GlyphLookup<G> {
    /// The glyph has no visible ink and needs no quad or blit.
    Empty,
    /// The glyph is cached and ready to draw.
    Ready(CachedGlyph<G>),
    /// A non-empty glyph could not be cached (for example, oversized).
    Missing,
    /// The cache was full and skipped rasterizing this glyph.
    Pinned,
}

/// Minimal backend adapter for painting chrome rectangles and glyphs.
pub trait ChromePaintSink {
    type Glyph;

    fn push_rect(
        &mut self,
        rect: (f32, f32, f32, f32),
        color: Srgb<u8>,
        alpha: u8,
        mode: ChromeRectMode,
    );

    fn lookup_glyph(
        &mut self,
        fonts: &mut FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> GlyphLookup<Self::Glyph>;

    fn push_glyph(
        &mut self,
        glyph: &Self::Glyph,
        placement: GlyphPlacement,
        color: Srgb<u8>,
    );
}

pub fn paint_card_spans<S: ChromePaintSink>(
    sink: &mut S,
    paint: Vec<CardPaint>,
) {
    for CardPaint { rect, color, alpha } in paint {
        sink.push_rect(rect, color, alpha, ChromeRectMode::Alpha);
    }
}

/// Shape a short chrome label and emit its positioned glyphs through `sink`.
pub fn paint_chrome_label<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    text: &str,
    spec: ChromeLabelSpec,
    color: Srgb<u8>,
) {
    let shaped = shape_chrome_label(fonts, text, spec.attrs);
    let cell = (fonts.cell_width() as f32, fonts.baseline_offset());
    let mut glyphs = Vec::with_capacity(shaped.len());
    let foreground = [color.red, color.green, color.blue];

    for sg in &shaped {
        let request = chrome_label_raster_request(fonts, sg, spec.attrs, foreground);
        let GlyphLookup::Ready(cached) = sink.lookup_glyph(fonts, request) else {
            continue;
        };
        let ink = ChromeGlyphInk::new(
            sg,
            (cached.raster.bearing[0], cached.raster.bearing[1]),
            (cached.raster.size[0], cached.raster.size[1]),
            cell,
        );
        glyphs.push((ink, cached.glyph));
    }
    let Some(layout) = layout_chrome_label(spec, glyphs.iter().map(|(ink, _)| ink)) else {
        return;
    };
    for (ink, glyph) in glyphs {
        let Some(placed) = layout.place(&ink) else {
            continue;
        };
        sink.push_glyph(&glyph, placed, color);
    }
}

pub fn paint_tab_bar_layer<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    plan: &TabBarPlan,
    surface_w: f32,
    bar_h: f32,
    elapsed: Duration,
    dragged: bool,
) {
    let cell_w = fonts.cell_width() as f32;
    let (rects, tabs) = if dragged {
        (
            dragged_tab_rects(plan, cell_w, bar_h, elapsed),
            plan.dragged_tab.as_slice(),
        )
    } else {
        (
            tab_bar_rects(plan, surface_w, cell_w, bar_h, elapsed),
            plan.tabs.as_slice(),
        )
    };
    for rect in rects {
        sink.push_rect(
            (rect.x, rect.y, rect.width, rect.height),
            rect.color,
            255,
            ChromeRectMode::Replace,
        );
    }
    for tab in tabs {
        if let Some(indicator) = &tab.indicator {
            paint_chrome_label(
                sink,
                fonts,
                indicator.label,
                indicator.label_spec,
                indicator.color,
            );
        }
        paint_chrome_label(sink, fonts, &tab.label, tab.label_spec, plan.label_fg);
    }
    if !dragged {
        let button = &plan.new_tab_button;
        paint_chrome_label(sink, fonts, &button.label, button.label_spec, plan.label_fg);
        for button in &plan.buttons {
            paint_chrome_label(sink, fonts, button.label, button.label_spec, plan.label_fg);
        }
    }
}

pub fn paint_tab_tooltip<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    surface_h: f32,
    style: &CardStyle,
) {
    let panel = tab_tooltip_layout(tooltip, tab_bar_h, surface_h, fonts.cell_height() as f32);
    paint_card_spans(sink, card_paint(panel, style));
    for (line, spec) in tooltip.labels(panel.1) {
        paint_chrome_label(sink, fonts, line, spec, style.text);
    }
}

/// Paint an overlay card and all of its labels. Returns whether every
/// non-empty glyph had a cached slot.
pub fn paint_overlay<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    overlay: Overlay,
    layout: &FrameLayout,
) -> bool {
    paint_card_spans(sink, overlay.rects);
    let mut text_complete = true;
    for label in overlay.labels {
        text_complete = paint_overlay_label_inner(
            sink,
            fonts,
            &label,
            layout,
            overlay.text_band,
            text_complete,
        );
    }
    text_complete
}

/// Paint one overlay label. Returns whether every non-empty glyph had a cached
/// slot.
pub fn paint_overlay_label<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    label: &Label,
    layout: &FrameLayout,
    text_band: Option<(f32, f32)>,
) -> bool {
    paint_overlay_label_inner(sink, fonts, label, layout, text_band, true)
}

/// Paint one overlay label without checking whether pinned atlas misses are
/// empty.
pub fn paint_overlay_label_unchecked<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    label: &Label,
    layout: &FrameLayout,
    text_band: Option<(f32, f32)>,
) {
    paint_overlay_label_inner(sink, fonts, label, layout, text_band, false);
}

fn paint_overlay_label_inner<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    label: &Label,
    layout: &FrameLayout,
    text_band: Option<(f32, f32)>,
    mut text_complete: bool,
) -> bool {
    let shaped = fonts.shape_plain_row(&label.cells);
    let foreground = [label.color.red, label.color.green, label.color.blue];

    for sg in &shaped {
        let request = GlyphRasterRequest::unscaled(sg, foreground);
        let cached = match sink.lookup_glyph(fonts, request) {
            GlyphLookup::Ready(cached) => cached,
            GlyphLookup::Empty => continue,
            GlyphLookup::Missing => {
                text_complete = false;
                continue;
            }
            GlyphLookup::Pinned => {
                // A full cache can reject even a space before it is rasterized.
                // An empty raster needs no quad, and we only need to check once
                // while completeness is still true.
                if text_complete {
                    let glyph = request.rasterize(fonts);
                    text_complete = glyph.width == 0 || glyph.height == 0;
                }
                continue;
            }
        };
        let Some(placed) = place_overlay_glyph(
            label,
            sg,
            cached.raster,
            layout,
            text_band,
            fonts.cell_height() as f32,
        ) else {
            continue;
        };
        sink.push_glyph(&cached.glyph, placed, label.color);
    }
    text_complete
}

pub fn paint_command_editor<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    completion: Vec<CompletionPaint>,
    layout: &FrameLayout,
) {
    for paint in completion {
        match paint {
            CompletionPaint::Rects(rects) => paint_card_spans(sink, rects),
            CompletionPaint::Label { label, .. } => {
                paint_overlay_label_inner(sink, fonts, &label, layout, None, false);
            }
        }
    }
}

pub fn paint_status_line_chrome<S: ChromePaintSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    snap: &TermSnapshot,
    surface_w: f32,
    layout: &FrameLayout,
) {
    let Some(row) = snap.status_line_row else {
        return;
    };
    let (top, bottom) = snapshot_row_y_edges(row, snap, layout);
    let color = status_line_chrome_color(snap);
    for rect in status_line_border_rects(top, bottom, surface_w, layout.cell_h) {
        sink.push_rect(rect, color, 255, ChromeRectMode::ReplacePixelSpan);
    }

    if layout.gutter_px <= 0.0 {
        return;
    }
    let Some(glyph) = status_line_marker_glyph(fonts) else {
        return;
    };
    let GlyphLookup::Ready(cached) = sink.lookup_glyph(
        fonts,
        GlyphRasterRequest::unscaled(&glyph, [color.red, color.green, color.blue]),
    ) else {
        return;
    };
    let [width, height] = cached.raster.size;
    let Some(rect) = status_line_marker_rect(layout, top, width, height) else {
        return;
    };
    sink.push_glyph(
        &cached.glyph,
        GlyphPlacement {
            x: rect.left..rect.right,
            y: rect.top..rect.bottom,
            sample_x: 0.0..width as f32,
            sample_y: 0.0..height as f32,
            sample_bounds: [0.0, 0.0, width as f32, height as f32],
            sampling: glyph_sampling(glyph.font_id, glyph.glyph_id),
        },
        color,
    );
}

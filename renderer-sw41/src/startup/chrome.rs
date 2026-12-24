use std::sync::Arc;

use font41::FontSystem;
use font41::GlyphRasterRequest;
use palette::Srgb;
use renderer41::card::CardPaint;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;
use renderer41::layout::row_hidden_by_sticky_prompt;
use renderer41::layout::snapshot_row_y;
use renderer41::layout::snapshot_row_y_edges;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::command_completion;
use renderer41::paint::gutter_marker_rect;
use renderer41::paint::gutter_marker_rgb;
use renderer41::paint::status_line_border_rects;
use renderer41::paint::status_line_chrome_color;
use renderer41::paint::status_line_marker_glyph;
use renderer41::paint::status_line_marker_rect;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use super::glyph_cache::GlyphCache;
use super::overlays::OverlayPainter;
use super::raster::blit_glyph_region;
use super::raster::fill_rect;
use super::raster::fill_rect_rgba;
use super::raster::pack_rgb;
use super::raster::pixel_span;
use super::raster::rect_i32;

pub(super) fn paint_command_editor(
    painter: &mut OverlayPainter<'_>,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    editor: &command_data41::CommandLineView,
    layout: &FrameLayout,
) {
    let style = CardStyle::new(&snap.palette, painter.font_system.cell_height() as f32);
    for paint in command_completion(snap, rows, editor, layout, &style, painter.font_system) {
        match paint {
            CompletionPaint::Rects(rects) => painter.surface.paint_spans(rects),
            CompletionPaint::Label { label, .. } => painter.paint_label(label, layout, None),
        }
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
) {
    let Some(row) = snap.status_line_row else {
        return;
    };
    let (top, bottom) = snapshot_row_y_edges(row, snap, layout);
    let color = status_line_chrome_color(snap);
    for (x, y, w, h) in status_line_border_rects(top, bottom, width as f32, layout.cell_h) {
        let (left, w) = pixel_span(x, x + w);
        let (top, h) = pixel_span(y, y + h);
        fill_rect(buffer, width, height, left, top, w, h, pack_rgb(color));
    }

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

pub(super) fn paint_gutter_markers(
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

pub(super) fn paint_card_spans(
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

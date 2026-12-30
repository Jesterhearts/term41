//! Shared terminal row emission over backend-neutral sinks.
//!
//! Hardware and software backends paint rows in different pass orders:
//! `renderer-hw41` populates per-row cached layers in one pass per dirty row,
//! while `renderer-sw41` sweeps backgrounds, gutter markers, middle images,
//! decorations/glyphs, and cursor overlays in z-ordered passes. Keeping the
//! per-row background, decoration, separator, gutter marker, and glyph
//! placement loops here keeps both backends in sync without imposing a single
//! pass structure.

use font41::FontSystem;
use font41::GlyphRasterRequest;
use font41::attrs::CellAttrs;
use palette::Srgb;
use palette::Srgba;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use super::GlyphLookup;
use super::ImageCoverageBand;
use super::background_paint;
use super::block_cursor_columns;
use super::block_separator_foreground;
use super::cell_background_spans;
use super::gutter_fill_bg_for_col0;
use super::gutter_marker_rect;
use super::gutter_marker_rgb;
use super::resolve_painted_row_cell;
use super::visible_row_cols;
use crate::decorations::block_separator_span;
use crate::decorations::cell_decoration_spans;
use crate::decorations::decorations_hidden_by_blink;
use crate::layout::ClipRect;
use crate::layout::FrameLayout;
use crate::text::CollectedGlyph;
use crate::text::TerminalGlyphPlacement;
use crate::text::drcs_context;
use crate::text::place_terminal_glyph;

/// Shared per-row metrics and render flags for background and decoration
/// passes.
pub struct RowEmitContext<'a> {
    pub snap: &'a TermSnapshot,
    pub row: &'a RowSnapshot,
    pub layout: &'a FrameLayout,
    pub row_edges: (f32, f32),
    pub effective_cell_w: f32,
    pub visible_cols: u32,
    pub has_wallpaper: bool,
    pub block_cursor: Option<(u32, u32)>,
}

impl<'a> RowEmitContext<'a> {
    pub fn new(
        snap: &'a TermSnapshot,
        row: &'a RowSnapshot,
        layout: &'a FrameLayout,
        row_edges: (f32, f32),
        has_wallpaper: bool,
        block_cursor: Option<(u32, u32)>,
    ) -> Self {
        let effective_cell_w =
            layout.cell_w * f32::from(row.line_attr.text_layout().0.columns_per_cell());
        let visible_cols = visible_row_cols(snap, row);
        Self {
            snap,
            row,
            layout,
            row_edges,
            effective_cell_w,
            visible_cols,
            has_wallpaper,
            block_cursor,
        }
    }
}

/// Minimal backend adapter for rasterizing and drawing terminal row glyphs.
pub trait RowGlyphSink {
    type Glyph;

    fn lookup_glyph(
        &mut self,
        fonts: &mut FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> GlyphLookup<Self::Glyph>;

    fn push_glyph(
        &mut self,
        glyph: &Self::Glyph,
        placement: TerminalGlyphPlacement,
        fg: Srgba<u8>,
    );

    fn on_glyph_pinned(&mut self) {}
}

/// Emit gutter column-0 background fill and per-cell background rectangles for
/// one row. The boolean argument reports whether the rectangle should cut out
/// the terminal surface layer (used by GPU transparency and behind-background
/// image compositing).
pub fn emit_row_backgrounds(
    ctx: &RowEmitContext<'_>,
    surface_width: f32,
    bg_alpha: u8,
    deep_image_coverage: &[ImageCoverageBand],
    mut push: impl FnMut(ClipRect, Srgba<u8>, bool),
) {
    let screen_row = ctx.row.screen_row;
    let cursor_columns = block_cursor_columns(ctx.row, screen_row, ctx.block_cursor);
    for col in 0..ctx.visible_cols {
        let painted = resolve_painted_row_cell(
            ctx.snap,
            ctx.row,
            col,
            cursor_columns.as_ref(),
            ctx.has_wallpaper,
        );
        if col == 0
            && ctx.layout.gutter_px > 0.0
            && let Some(gutter_bg) = gutter_fill_bg_for_col0(
                ctx.snap,
                ctx.row,
                screen_row,
                ctx.block_cursor,
                ctx.has_wallpaper,
            )
        {
            let gutter = background_paint(gutter_bg, bg_alpha, ctx.has_wallpaper);
            push(
                ClipRect {
                    left: 0.0,
                    top: ctx.row_edges.0,
                    right: ctx.layout.gutter_px,
                    bottom: ctx.row_edges.1,
                },
                gutter,
                bg_alpha < 255,
            );
        }
        for span in cell_background_spans(
            ctx.snap,
            ctx.row,
            screen_row,
            col,
            &painted,
            ctx.has_wallpaper,
            (ctx.layout.gutter_px, ctx.effective_cell_w, surface_width),
        ) {
            span.paint_rects(
                ctx.row_edges,
                bg_alpha,
                ctx.has_wallpaper,
                deep_image_coverage,
                |rect, fill| {
                    // Default fills yield where images draw. Their opaque
                    // fragments already replace the base in uncovered areas.
                    let cutout = bg_alpha < 255 || (fill.alpha == 255 && !span.yields_to_image);
                    push(rect, fill, cutout);
                },
            );
        }
    }
}

/// Emit underline, overline, strikethrough, and hyperlink decoration rectangles
/// clipped to `ctx.row_edges`.
pub fn emit_row_decorations(
    ctx: &RowEmitContext<'_>,
    blink_off: bool,
    rapid_blink_off: bool,
    mut push: impl FnMut(ClipRect, Srgba<u8>),
) {
    let (row_top, row_bottom) = ctx.row_edges;
    let cursor_columns = block_cursor_columns(ctx.row, ctx.row.screen_row, ctx.block_cursor);
    for col in 0..ctx.visible_cols {
        let attrs = ctx.row.attrs[col as usize];
        if attrs.contains(CellAttrs::HIDDEN)
            || (!attrs.intersects(
                CellAttrs::UNDERLINE_MASK | CellAttrs::OVERLINE | CellAttrs::STRIKETHROUGH,
            ) && !ctx.row.has_link[col as usize])
        {
            continue;
        }
        if decorations_hidden_by_blink(ctx.snap, attrs, blink_off, rapid_blink_off) {
            continue;
        }
        let cell_x = ctx.layout.gutter_px + col as f32 * ctx.effective_cell_w;
        let painted = resolve_painted_row_cell(
            ctx.snap,
            ctx.row,
            col,
            cursor_columns.as_ref(),
            ctx.has_wallpaper,
        );
        cell_decoration_spans(
            ctx.snap,
            ctx.row,
            col as usize,
            (cell_x, row_top, ctx.effective_cell_w, ctx.layout.cell_h),
            painted.fg.color,
            |(x, y, w, h), color| {
                // Keep decorations inside the row's own vertical bounds so
                // fractional row pitches never leak into neighboring rows.
                let top = y.max(row_top);
                let bottom = (y + h).min(row_bottom);
                if top < bottom {
                    push(
                        ClipRect {
                            left: x,
                            top,
                            right: x + w,
                            bottom,
                        },
                        Srgba::new(color.red, color.green, color.blue, painted.fg.alpha),
                    );
                }
            },
        );
    }
}

/// Emit the horizontal rule for a shell-integration block separator row.
pub fn emit_block_separator(
    snap: &TermSnapshot,
    row_top: f32,
    layout: &FrameLayout,
    has_wallpaper: bool,
    mut push: impl FnMut((f32, f32, f32, f32), Srgba<u8>),
) {
    let rect = block_separator_span(snap, row_top, layout);
    let color = block_separator_foreground(snap, has_wallpaper);
    push(rect, Srgba::new(color.red, color.green, color.blue, 72));
}

/// Emit the shell-integration gutter status marker for a prompt row.
pub fn emit_gutter_marker(
    row: &RowSnapshot,
    layout: &FrameLayout,
    row_top: f32,
    mut push: impl FnMut((f32, f32, f32, f32), Srgb<u8>),
) {
    if layout.gutter_px <= 0.0 || !row.prompt_start {
        return;
    }
    let rect = gutter_marker_rect(layout.gutter_px, layout.cell_h, row_top);
    let [r, g, b] = gutter_marker_rgb(row.exit_status);
    push(rect, Srgb::new(r, g, b));
}

/// Rasterize and place collected terminal glyphs for one row through `sink`.
pub fn emit_row_glyphs<S: RowGlyphSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    snap: &TermSnapshot,
    glyphs: &[CollectedGlyph],
    row_edges: (f32, f32),
    effective_cell_w: f32,
    layout: &FrameLayout,
) {
    let drcs = Some(drcs_context(snap));
    for glyph in glyphs {
        let request = glyph.raster_request(drcs);
        let raster_scale = request.raster_scale;
        let cached = match sink.lookup_glyph(fonts, request) {
            GlyphLookup::Ready(cached) => cached,
            GlyphLookup::Pinned => {
                sink.on_glyph_pinned();
                continue;
            }
            GlyphLookup::Empty | GlyphLookup::Missing => continue,
        };
        let Some(placement) = place_terminal_glyph(
            glyph,
            cached.raster,
            raster_scale,
            row_edges,
            effective_cell_w,
            layout,
            fonts.cell_height(),
        ) else {
            continue;
        };
        sink.push_glyph(&cached.glyph, placement, glyph.fg);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use config41::ColorPalette;
    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::row_cache::blank_row;

    fn test_layout(
        cell_w: f32,
        cell_h: f32,
        gutter_px: f32,
    ) -> FrameLayout {
        FrameLayout {
            cell_w,
            cell_h,
            baseline: cell_h * 0.75,
            gutter_px,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        }
    }

    #[test]
    fn gutter_marker_emits_only_for_prompt_rows_with_visible_gutter() {
        let mut row = blank_row(0, 4, &ColorPalette::default());
        let layout = test_layout(8.0, 20.0, 12.0);
        let mut emitted = Vec::new();
        emit_gutter_marker(&row, &layout, 5.0, |rect, rgb| emitted.push((rect, rgb)));
        assert!(emitted.is_empty());

        row.prompt_start = true;
        row.exit_status = Some(0);
        emit_gutter_marker(&row, &test_layout(8.0, 20.0, 0.0), 5.0, |rect, rgb| {
            emitted.push((rect, rgb));
        });
        assert!(emitted.is_empty());

        emit_gutter_marker(&row, &layout, 5.0, |rect, rgb| emitted.push((rect, rgb)));
        assert_eq!(emitted.len(), 1);
        let ((x, y, w, h), rgb) = emitted[0];
        assert!((x - 2.4).abs() < 0.001);
        assert!((y - 6.0).abs() < 0.001);
        assert!((w - 7.2).abs() < 0.001);
        assert!((h - 18.0).abs() < 0.001);
        let [r, g, b] = gutter_marker_rgb(Some(0));
        assert_eq!(rgb, Srgb::new(r, g, b));
    }

    #[test]
    fn row_decorations_follow_blink_phase_and_clip_to_row_bounds() {
        let mut term = TestTerm::new(3, 1, 0, 16, 8);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        let row = Arc::make_mut(&mut snap.rows[0]);
        let dec = CellAttrs::SINGLE_UNDERLINE | CellAttrs::OVERLINE | CellAttrs::STRIKETHROUGH;
        row.attrs[0] = dec | CellAttrs::BLINK;
        row.attrs[1] = dec | CellAttrs::RAPID_BLINK;
        row.attrs[2] = CellAttrs::DOUBLE_UNDERLINE;
        row.fg.fill(Srgb::new(255, 255, 255));

        let layout = test_layout(8.0, 2.0, 0.0);
        let ctx = RowEmitContext::new(&snap, &snap.rows[0], &layout, (2.0, 4.0), false, None);
        let mut rects = Vec::new();
        emit_row_decorations(&ctx, true, false, |rect, _| rects.push(rect));
        // Col 0 is hidden by slow blink; col 1 emits 3 lines; col 2 clips
        // double underline to the lower line inside the 2px row.
        assert_eq!(rects.len(), 4);
        assert!(
            rects
                .iter()
                .all(|rect| rect.top >= 2.0 && rect.bottom <= 4.0)
        );
    }

    #[test]
    fn block_separator_uses_resolved_foreground_with_fixed_alpha() {
        let mut term = TestTerm::new(4, 1, 0, 20, 10);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        Arc::make_mut(&mut snap.palette).bg = Srgb::new(32, 64, 96);
        Arc::make_mut(&mut snap.palette).fg = Srgb::new(255, 255, 255);
        let layout = test_layout(10.0, 20.0, 10.0);

        for (reverse, has_wallpaper, expected) in [
            (false, false, Srgba::new(255, 255, 255, 72)),
            (true, false, Srgba::new(32, 64, 96, 72)),
            (true, true, Srgba::new(255, 255, 255, 72)),
        ] {
            snap.screen_reverse = reverse;
            let mut emitted = Vec::new();
            emit_block_separator(&snap, 0.0, &layout, has_wallpaper, |rect, color| {
                emitted.push((rect, color));
            });
            assert_eq!(emitted.len(), 1);
            assert_eq!(emitted[0].1, expected);
        }
    }
}

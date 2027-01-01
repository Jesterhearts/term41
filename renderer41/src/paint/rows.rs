//! Shared terminal row emission over backend-neutral sinks.
//!
//! Hardware and software backends paint rows in different pass orders:
//! `renderer-hw41` populates per-row cached layers in one pass per dirty row,
//! while `renderer-sw41` sweeps backgrounds, gutter markers, middle images,
//! decorations/glyphs, and cursor overlays in z-ordered passes. Keeping the
//! per-row background, decoration, separator, gutter marker, and glyph
//! placement loops here keeps both backends in sync without imposing a single
//! pass structure.

use std::cell::OnceCell;
use std::ops::Range;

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
use super::block_cursor_cell_fg;
use super::block_cursor_columns;
use super::block_separator_foreground;
use super::cell_background_spans;
use super::gutter_fill_bg_for_col0;
use super::gutter_marker_rect;
use super::gutter_marker_rgb;
use super::pixel_edge;
use super::resolve_painted_row_cell;
use super::row_paintable_cols;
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
use crate::text::shear_offset;

/// Shared per-row metrics and render flags for background, decoration, and
/// glyph passes.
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

enum CursorFgSpans {
    Empty,
    Single((Range<f32>, Srgba<u8>)),
    Many(Vec<(Range<f32>, Srgba<u8>)>),
}

impl CursorFgSpans {
    fn as_slice(&self) -> &[(Range<f32>, Srgba<u8>)] {
        match self {
            Self::Empty => &[],
            Self::Single(span) => std::slice::from_ref(span),
            Self::Many(spans) => spans.as_slice(),
        }
    }

    fn push(
        &mut self,
        range: Range<f32>,
        color: Srgba<u8>,
    ) {
        if range.start >= range.end {
            return;
        }
        match self {
            Self::Empty => *self = Self::Single((range, color)),
            Self::Single((existing_range, existing_color)) => {
                if *existing_color == color && existing_range.end == range.start {
                    existing_range.end = range.end;
                } else {
                    let first = (existing_range.clone(), *existing_color);
                    *self = Self::Many(vec![first, (range, color)]);
                }
            }
            Self::Many(spans) => {
                if let Some((last_range, last_color)) = spans.last_mut()
                    && *last_color == color
                    && last_range.end == range.start
                {
                    last_range.end = range.end;
                } else {
                    spans.push((range, color));
                }
            }
        }
    }
}

/// Build the sorted horizontal pixel spans where the block cursor overrides
/// glyph foreground color. Snapping each column edge with `pixel_edge` covers
/// the same pixel centers as the block cursor background rectangle and avoids
/// zero-pixel sub-slices at fractional cell widths.
fn block_cursor_spans(ctx: &RowEmitContext<'_>) -> CursorFgSpans {
    let mut spans = CursorFgSpans::Empty;
    let Some(columns) = block_cursor_columns(ctx.row, ctx.row.screen_row, ctx.block_cursor) else {
        return spans;
    };
    let end_col = columns
        .end
        .min(ctx.visible_cols)
        .min(row_paintable_cols(ctx.row) as u32);
    for col in columns.start..end_col {
        let Some(fg) = block_cursor_cell_fg(ctx.snap, ctx.row, col, &columns) else {
            continue;
        };
        let left = pixel_edge(ctx.layout.gutter_px + col as f32 * ctx.effective_cell_w) as f32;
        let right =
            pixel_edge(ctx.layout.gutter_px + (col + 1) as f32 * ctx.effective_cell_w) as f32;
        spans.push(left..right, fg);
    }
    spans
}

fn cursor_fg_at_column(
    spans: &[(Range<f32>, Srgba<u8>)],
    col: u16,
    gutter_px: f32,
    effective_cell_w: f32,
) -> Option<Srgba<u8>> {
    let left = pixel_edge(gutter_px + f32::from(col) * effective_cell_w) as f32;
    let right = pixel_edge(gutter_px + f32::from(col + 1) * effective_cell_w) as f32;
    (left < right)
        .then(|| {
            spans
                .iter()
                .find(|(span, _)| span.start <= left && right <= span.end)
                .map(|(_, fg)| *fg)
        })
        .flatten()
}

fn slice_placement_x(
    placement: &TerminalGlyphPlacement,
    sub_x: Range<f32>,
) -> Option<TerminalGlyphPlacement> {
    if pixel_edge(sub_x.start) >= pixel_edge(sub_x.end) {
        return None;
    }
    let (ref draw_x, ref tex_x) = placement.x;
    if sub_x == *draw_x {
        return Some(placement.clone());
    }
    let scale = (tex_x.end - tex_x.start) / (draw_x.end - draw_x.start);
    let tex_at = |x: f32| {
        if x == draw_x.start {
            tex_x.start
        } else if x == draw_x.end {
            tex_x.end
        } else {
            tex_x.start + (x - draw_x.start) * scale
        }
    };
    Some(TerminalGlyphPlacement {
        x: (
            sub_x.start..sub_x.end,
            tex_at(sub_x.start)..tex_at(sub_x.end),
        ),
        ..placement.clone()
    })
}

fn clip_sheared_placement_x(
    placement: &TerminalGlyphPlacement,
    clip_x: Range<f32>,
    screen_bounds: Range<f32>,
) -> Option<TerminalGlyphPlacement> {
    if pixel_edge(clip_x.start) >= pixel_edge(clip_x.end) {
        return None;
    }
    if clip_x == screen_bounds {
        return Some(placement.clone());
    }
    // Keep outer unclipped edges strictly outside the sheared quad so GPU
    // fragment clipping only tests the vertical cursor boundaries.
    let left = if clip_x.start == screen_bounds.start {
        screen_bounds.start.floor() - 1.0
    } else {
        clip_x.start
    };
    let right = if clip_x.end == screen_bounds.end {
        screen_bounds.end.ceil() + 1.0
    } else {
        clip_x.end
    };
    Some(TerminalGlyphPlacement {
        clip_x: Some(left..right),
        ..placement.clone()
    })
}

fn partition_x_by_cursor(
    bounds: Range<f32>,
    base_fg: Srgba<u8>,
    cursor_spans: &[(Range<f32>, Srgba<u8>)],
    mut emit_range: impl FnMut(Range<f32>, Srgba<u8>),
) {
    let mut cursor = bounds.start;
    for (span, span_fg) in cursor_spans {
        if span.end <= cursor {
            continue;
        }
        if span.start >= bounds.end {
            break;
        }
        let overlap_start = span.start.max(cursor);
        let overlap_end = span.end.min(bounds.end);
        if cursor < overlap_start {
            emit_range(cursor..overlap_start, base_fg);
        }
        if overlap_start < overlap_end {
            emit_range(overlap_start..overlap_end, *span_fg);
        }
        cursor = overlap_end;
    }
    if cursor < bounds.end {
        emit_range(cursor..bounds.end, base_fg);
    }
}

fn for_each_cursor_slice(
    placement: &TerminalGlyphPlacement,
    base_fg: Srgba<u8>,
    cursor_spans: &[(Range<f32>, Srgba<u8>)],
    mut emit: impl FnMut(TerminalGlyphPlacement, Srgba<u8>),
) {
    if placement.shear.0 == 0.0 {
        partition_x_by_cursor(placement.x.0.clone(), base_fg, cursor_spans, |sub_x, fg| {
            if let Some(slice) = slice_placement_x(placement, sub_x) {
                emit(slice, fg);
            }
        });
        return;
    }
    let top = shear_offset(placement.shear, placement.y.0.start);
    let bottom = shear_offset(placement.shear, placement.y.0.end);
    let screen_bounds =
        (placement.x.0.start + top.min(bottom))..(placement.x.0.end + top.max(bottom));
    partition_x_by_cursor(
        screen_bounds.clone(),
        base_fg,
        cursor_spans,
        |clip_x, fg| {
            if let Some(slice) = clip_sheared_placement_x(placement, clip_x, screen_bounds.clone())
            {
                emit(slice, fg);
            }
        },
    );
}

/// Rasterize and place collected terminal glyphs for one row through `sink`.
/// Splits any glyph placement that crosses the block cursor so ligatures and
/// wide glyphs stay connected while ink inside the cursor uses cursor text
/// colors.
pub fn emit_row_glyphs<S: RowGlyphSink>(
    sink: &mut S,
    fonts: &mut FontSystem,
    ctx: &RowEmitContext<'_>,
    glyphs: &[CollectedGlyph],
) {
    let drcs = Some(drcs_context(ctx.snap));
    let cursor_spans = block_cursor_spans(ctx);
    let spans = cursor_spans.as_slice();
    for glyph in glyphs {
        let mut request = glyph.raster_request(drcs);
        let initial_fg = if spans.is_empty() {
            glyph.fg
        } else {
            let fg =
                cursor_fg_at_column(spans, glyph.col, ctx.layout.gutter_px, ctx.effective_cell_w)
                    .unwrap_or(glyph.fg);
            request.foreground = [fg.red, fg.green, fg.blue];
            fg
        };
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
            request.raster_scale,
            ctx.row_edges,
            ctx.effective_cell_w,
            ctx.layout,
            fonts.cell_height(),
        ) else {
            continue;
        };
        if spans.is_empty() {
            sink.push_glyph(&cached.glyph, placement, glyph.fg);
            continue;
        }
        let initial_key = OnceCell::new();
        for_each_cursor_slice(&placement, glyph.fg, spans, |slice, piece_fg| {
            if piece_fg.color == initial_fg.color {
                sink.push_glyph(&cached.glyph, slice, piece_fg);
                return;
            }
            let piece_request = GlyphRasterRequest {
                foreground: [piece_fg.red, piece_fg.green, piece_fg.blue],
                ..request
            };
            let base_key = *initial_key.get_or_init(|| request.cache_key(fonts));
            if piece_request.cache_key(fonts) == base_key {
                sink.push_glyph(&cached.glyph, slice, piece_fg);
                return;
            }
            match sink.lookup_glyph(fonts, piece_request) {
                GlyphLookup::Ready(piece_cached) => {
                    sink.push_glyph(&piece_cached.glyph, slice, piece_fg);
                }
                GlyphLookup::Pinned => sink.on_glyph_pinned(),
                GlyphLookup::Empty | GlyphLookup::Missing => {}
            }
        });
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

    #[test]
    fn block_cursor_preserves_ligatures_and_recolors_only_cursor_slice() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = TestTerm::new(4, 1, 0, fonts.cell_height(), fonts.cell_width());
        // Fairfax HD forms a 2-cell GSUB ligature for U+E026 followed by
        // U+E041.
        term.process("\u{e026}\u{e041}".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        Arc::make_mut(&mut snap.palette).cursor_text = Some(Srgb::new(10, 20, 30));
        let row = &snap.rows[0];
        let glyphs = crate::text::collect_row_glyphs(&mut fonts, &snap, row, 2, false, false);
        assert_eq!(glyphs.len(), 1);
        assert_eq!(glyphs[0].cells_wide, 2);

        let cell_w = fonts.cell_width() as f32;
        let layout = test_layout(cell_w, fonts.cell_height() as f32, 0.0);
        let base_fg = Srgba::new(
            snap.palette.fg.red,
            snap.palette.fg.green,
            snap.palette.fg.blue,
            255,
        );
        let cursor_fg = Srgba::new(10, 20, 30, 255);

        let emit = |fonts: &mut FontSystem, cursor, glyphs: &[CollectedGlyph]| {
            let ctx = RowEmitContext::new(&snap, row, &layout, (0.0, layout.cell_h), false, cursor);
            let mut sink = crate::test_support::RecordingRowGlyphSink::default();
            emit_row_glyphs(&mut sink, fonts, &ctx, glyphs);
            sink
        };

        // Regardless of which cell of the ligature holds the block cursor,
        // the ligature stays intact as one glyph and its emitted slices
        // partition the unsplit placement with cursor_fg inside the cursor
        // column and base_fg outside.
        let off = emit(&mut fonts, None, &glyphs);
        assert_eq!(off.glyphs.len(), 1);
        assert_eq!(off.glyphs[0].fg, base_fg);

        let assert_partition = |sink: &crate::test_support::RecordingRowGlyphSink,
                                full: &TerminalGlyphPlacement,
                                cursor_span: Range<f32>| {
            assert_eq!(sink.lookup_count(), 1);
            assert!(!sink.glyphs.is_empty());
            assert_eq!(
                sink.glyphs.first().unwrap().placement.x.0.start,
                full.x.0.start
            );
            assert_eq!(sink.glyphs.last().unwrap().placement.x.0.end, full.x.0.end);
            assert_eq!(
                sink.glyphs.first().unwrap().placement.x.1.start,
                full.x.1.start
            );
            assert_eq!(sink.glyphs.last().unwrap().placement.x.1.end, full.x.1.end);
            for pair in sink.glyphs.windows(2) {
                assert_eq!(pair[0].placement.x.0.end, pair[1].placement.x.0.start);
                assert_eq!(pair[0].placement.x.1.end, pair[1].placement.x.1.start);
            }
            for slice in &sink.glyphs {
                let inside = slice.placement.x.0.start >= cursor_span.start
                    && slice.placement.x.0.end <= cursor_span.end;
                let outside = slice.placement.x.0.end <= cursor_span.start
                    || slice.placement.x.0.start >= cursor_span.end;
                assert!(inside || outside);
                assert_eq!(slice.fg, if inside { cursor_fg } else { base_fg });
            }
        };

        let on_col0 = emit(&mut fonts, Some((0, 0)), &glyphs);
        let on_col1 = emit(&mut fonts, Some((0, 1)), &glyphs);
        assert_partition(&on_col0, &off.glyphs[0].placement, 0.0..cell_w);
        assert_partition(&on_col1, &off.glyphs[0].placement, cell_w..2.0 * cell_w);
        assert!(on_col0.glyphs.iter().any(|slice| slice.fg == cursor_fg));
        assert!(on_col1.glyphs.iter().all(|slice| slice.fg == base_fg));

        // When a single multi-cell glyph's ink spans across both columns
        // (such as a wide programming ligature), emitting splits it seamlessly
        // at the cursor column boundary with one atlas lookup.
        let wide_glyph = vec![CollectedGlyph {
            x_scale: 2.0,
            ..glyphs[0]
        }];
        let unsplit = emit(&mut fonts, None, &wide_glyph);
        assert_eq!(unsplit.glyphs.len(), 1);
        let full = &unsplit.glyphs[0].placement;
        assert!(full.x.0.start < cell_w && full.x.0.end > cell_w);

        for cursor_col in [0_u32, 1] {
            let span = cursor_col as f32 * cell_w..(cursor_col + 1) as f32 * cell_w;
            let sink = emit(&mut fonts, Some((0, cursor_col)), &wide_glyph);
            assert_partition(&sink, full, span);
            assert!(sink.glyphs.iter().any(|slice| slice.fg == cursor_fg));
            assert!(sink.glyphs.iter().any(|slice| slice.fg == base_fg));
        }
    }

    #[test]
    fn wide_overhanging_ligature_splits_into_three_slices_for_middle_cursor() {
        let fonts = FontSystem::embedded(16.0, 1);
        let cell_w = fonts.cell_width() as f32;
        let layout = test_layout(cell_w, fonts.cell_height() as f32, 0.0);
        let base_fg = Srgba::new(220, 220, 220, 255);
        let cursor_fg = Srgba::new(15, 25, 35, 255);

        // Simulate a 3-cell ligature anchored at column 4 with negative
        // x_offset spanning columns 2..5 (like Fira Code / JetBrains Mono
        // spacer + wide glyph ligatures for "- [ ]").
        let placement = TerminalGlyphPlacement {
            x: (2.0 * cell_w..5.0 * cell_w, 0.0..3.0 * cell_w),
            y: (0.0..layout.cell_h, 0.0..layout.cell_h),
            sample_bounds: [0.0, 0.0, 3.0 * cell_w, layout.cell_h],
            sampling: crate::text::GlyphSampling::Linear,
            shear: (0.0, layout.baseline),
            clip_x: None,
        };

        let slices_for = |cursor_col: u32| {
            let span = (
                cursor_col as f32 * cell_w..(cursor_col + 1) as f32 * cell_w,
                cursor_fg,
            );
            let mut out = Vec::new();
            for_each_cursor_slice(&placement, base_fg, &[span], |slice, fg| {
                out.push((slice.x.0, slice.x.1, fg));
            });
            out
        };

        assert_eq!(
            slices_for(2),
            vec![
                (2.0 * cell_w..3.0 * cell_w, 0.0..cell_w, cursor_fg),
                (3.0 * cell_w..5.0 * cell_w, cell_w..3.0 * cell_w, base_fg),
            ]
        );
        assert_eq!(
            slices_for(3),
            vec![
                (2.0 * cell_w..3.0 * cell_w, 0.0..cell_w, base_fg),
                (3.0 * cell_w..4.0 * cell_w, cell_w..2.0 * cell_w, cursor_fg),
                (
                    4.0 * cell_w..5.0 * cell_w,
                    2.0 * cell_w..3.0 * cell_w,
                    base_fg
                ),
            ]
        );
        assert_eq!(
            slices_for(4),
            vec![
                (2.0 * cell_w..4.0 * cell_w, 0.0..2.0 * cell_w, base_fg),
                (
                    4.0 * cell_w..5.0 * cell_w,
                    2.0 * cell_w..3.0 * cell_w,
                    cursor_fg
                ),
            ]
        );
    }

    #[test]
    fn block_cursor_slice_respects_selection_and_concealed_overhang() {
        let fonts = FontSystem::embedded(16.0, 1);
        let mut term = TestTerm::new(3, 1, 0, fonts.cell_height(), fonts.cell_width());
        term.process("\u{e026}\u{e041} ".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        Arc::make_mut(&mut snap.palette).cursor_text = Some(Srgb::new(11, 22, 33));
        let layout = test_layout(fonts.cell_width() as f32, fonts.cell_height() as f32, 0.0);

        // Selection takes precedence over block cursor, so the cursor span is
        // suppressed on selected columns.
        {
            let mut selected_snap = snap.clone();
            let row = Arc::make_mut(&mut selected_snap.rows[0]);
            row.selected = vec![true, true, false];
            let ctx = RowEmitContext::new(
                &selected_snap,
                &selected_snap.rows[0],
                &layout,
                (0.0, layout.cell_h),
                false,
                Some((0, 0)),
            );
            assert!(block_cursor_spans(&ctx).as_slice().is_empty());
        }

        // A concealed cell with the block cursor keeps a visible cursor text
        // color so overhanging ink from a neighboring visible glyph is not
        // erased to alpha 0.
        {
            let mut hidden_snap = snap.clone();
            let row = Arc::make_mut(&mut hidden_snap.rows[0]);
            row.attrs[1] = CellAttrs::HIDDEN;
            let ctx = RowEmitContext::new(
                &hidden_snap,
                &hidden_snap.rows[0],
                &layout,
                (0.0, layout.cell_h),
                false,
                Some((0, 1)),
            );
            let spans = block_cursor_spans(&ctx);
            assert_eq!(spans.as_slice().len(), 1);
            assert_eq!(spans.as_slice()[0].1, Srgba::new(11, 22, 33, 255));
        }
    }

    #[test]
    fn block_cursor_on_foreground_color_glyph_uses_cursor_foreground_raster() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = TestTerm::new(4, 1, 0, fonts.cell_height(), fonts.cell_width());
        // Register a 2-cell foreground-colored glossary glyph.
        let wide_square = std::str::from_utf8(terminal41::test_support::FOREGROUND_SQUARE)
            .unwrap()
            .replace("reply=0;", "reply=0;width=2;");
        term.process(wide_square.as_bytes());
        term.process("\x1b[38;2;200;100;50m\u{100000} ".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        Arc::make_mut(&mut snap.palette).cursor_text = Some(Srgb::new(10, 20, 30));
        let row = &snap.rows[0];
        let glyphs = crate::text::collect_row_glyphs(&mut fonts, &snap, row, 2, false, false);
        assert_eq!(glyphs.len(), 1);
        assert_eq!(glyphs[0].font_id, font41::FontId::Glossary);
        assert_eq!(glyphs[0].cells_wide, 2);

        let drcs = Some(drcs_context(&snap));
        let key_base = glyphs[0].raster_request(drcs).cache_key(&fonts);
        let mut cursor_req = glyphs[0].raster_request(drcs);
        cursor_req.foreground = [10, 20, 30];
        assert_ne!(cursor_req.cache_key(&fonts), key_base);

        let layout = test_layout(fonts.cell_width() as f32, fonts.cell_height() as f32, 0.0);
        // Cursor on column 1 straddles the 2-cell foreground-colored glyph, so
        // each half must rasterize with its own foreground color.
        let ctx = RowEmitContext::new(
            &snap,
            row,
            &layout,
            (0.0, layout.cell_h),
            false,
            Some((0, 1)),
        );
        let mut sink = crate::test_support::RecordingRowGlyphSink::default();
        emit_row_glyphs(&mut sink, &mut fonts, &ctx, &glyphs);
        assert_eq!(sink.lookup_count(), 2);
        assert_eq!(sink.glyphs.len(), 2);
        assert_eq!(sink.glyphs[0].fg, Srgba::new(200, 100, 50, 255));
        assert_eq!(sink.glyphs[1].fg, Srgba::new(10, 20, 30, 255));
        assert_eq!(sink.glyphs[0].raster_foreground, [200, 100, 50]);
        assert_eq!(sink.glyphs[1].raster_foreground, [10, 20, 30]);

        // When a 1-cell foreground-colored glyph is completely inside the
        // block cursor, only one lookup (using cursor foreground) is needed.
        let mut single = TestTerm::new(2, 1, 0, fonts.cell_height(), fonts.cell_width());
        single.process(terminal41::test_support::FOREGROUND_SQUARE);
        single.process("\x1b[38;2;200;100;50m\u{100000}".as_bytes());
        let (_, mut single_out) = terminal41::terminal_snapshot_buffer(&mut single.inner);
        let mut single_snap = single_out.read().as_ref().clone();
        Arc::make_mut(&mut single_snap.palette).cursor_text = Some(Srgb::new(10, 20, 30));
        let single_glyphs = crate::text::collect_row_glyphs(
            &mut fonts,
            &single_snap,
            &single_snap.rows[0],
            1,
            false,
            false,
        );
        let single_ctx = RowEmitContext::new(
            &single_snap,
            &single_snap.rows[0],
            &layout,
            (0.0, layout.cell_h),
            false,
            Some((0, 0)),
        );
        let mut single_sink = crate::test_support::RecordingRowGlyphSink::default();
        emit_row_glyphs(&mut single_sink, &mut fonts, &single_ctx, &single_glyphs);
        assert_eq!(single_sink.lookup_count(), 1);
        assert_eq!(single_sink.glyphs.len(), 1);
        assert_eq!(single_sink.glyphs[0].raster_foreground, [10, 20, 30]);
    }

    #[test]
    fn fractional_cell_width_cursor_splits_without_zero_pixel_slivers() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = TestTerm::new(3, 1, 0, fonts.cell_height(), fonts.cell_width());
        term.process(" \u{2588} ".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        Arc::make_mut(&mut snap.palette).cursor_text = Some(Srgb::new(5, 6, 7));
        let row = &snap.rows[0];
        let glyphs = crate::text::collect_row_glyphs(&mut fonts, &snap, row, 3, false, false);
        assert_eq!(glyphs.len(), 1);
        assert!(glyphs[0].fills_cell);

        let layout = test_layout(8.3, fonts.cell_height() as f32, 0.0);
        let ctx = RowEmitContext::new(
            &snap,
            row,
            &layout,
            (0.0, layout.cell_h),
            false,
            Some((0, 1)),
        );
        let mut sink = crate::test_support::RecordingRowGlyphSink::default();
        emit_row_glyphs(&mut sink, &mut fonts, &ctx, &glyphs);
        assert_eq!(sink.glyphs.len(), 1);
        assert_eq!(sink.glyphs[0].fg, Srgba::new(5, 6, 7, 255));
    }

    #[test]
    fn synthetic_italic_ligature_clips_in_screen_space_after_shear() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = TestTerm::new(4, 1, 0, fonts.cell_height(), fonts.cell_width());
        // Embedded Fairfax HD has no italic face, so SGR 3 produces a sheared
        // synthetic italic ligature.
        term.process("\x1b[3m\u{e026}\u{e041}  ".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        Arc::make_mut(&mut snap.palette).cursor_text = Some(Srgb::new(10, 20, 30));
        let row = &snap.rows[0];
        let glyphs = crate::text::collect_row_glyphs(&mut fonts, &snap, row, 2, false, false);
        assert_eq!(glyphs.len(), 1);
        assert!(glyphs[0].synth_italic);

        // Stretch the ligature across two cells so it crosses the vertical
        // cursor boundary between columns 0 and 1.
        let wide_italic = vec![CollectedGlyph {
            x_scale: 2.0,
            ..glyphs[0]
        }];
        let cell_w = fonts.cell_width() as f32;
        let layout = test_layout(cell_w, fonts.cell_height() as f32, 0.0);
        let base_fg = Srgba::new(
            snap.palette.fg.red,
            snap.palette.fg.green,
            snap.palette.fg.blue,
            255,
        );
        let cursor_fg = Srgba::new(10, 20, 30, 255);

        let emit = |fonts: &mut FontSystem, cursor| {
            let ctx = RowEmitContext::new(&snap, row, &layout, (0.0, layout.cell_h), false, cursor);
            let mut sink = crate::test_support::RecordingRowGlyphSink::default();
            emit_row_glyphs(&mut sink, fonts, &ctx, &wide_italic);
            sink
        };

        let unsplit = emit(&mut fonts, None);
        assert_eq!(unsplit.glyphs.len(), 1);
        let full = &unsplit.glyphs[0].placement;
        assert!(full.shear.0 > 0.0);
        assert!(full.clip_x.is_none());

        let sink = emit(&mut fonts, Some((0, 1)));
        assert_eq!(sink.lookup_count(), 1);
        assert!(sink.glyphs.len() >= 2);
        // Every slice preserves the full unsheared x/tex_x and shear, clipping
        // only in screen space after shear along the vertical cursor edges.
        for slice in &sink.glyphs {
            assert_eq!(slice.placement.x, full.x);
            assert_eq!(slice.placement.shear, full.shear);
            let clip = slice.placement.clip_x.as_ref().expect("sheared clip_x");
            assert_eq!(
                slice.placement.atlas_quad([0, 0]).clip_x,
                Some([clip.start, clip.end])
            );
        }
        assert_eq!(sink.glyphs[0].fg, base_fg);
        assert_eq!(
            sink.glyphs[0].placement.clip_x.as_ref().unwrap().end,
            cell_w
        );
        assert_eq!(sink.glyphs[1].fg, cursor_fg);
        let cursor_clip = sink.glyphs[1].placement.clip_x.as_ref().unwrap();
        assert_eq!(cursor_clip.start, cell_w);
        if sink.glyphs.len() == 3 {
            assert_eq!(cursor_clip.end, 2.0 * cell_w);
            assert_eq!(sink.glyphs[2].fg, base_fg);
            assert_eq!(
                sink.glyphs[2].placement.clip_x.as_ref().unwrap().start,
                2.0 * cell_w
            );
        } else {
            assert!(cursor_clip.end > 2.0 * cell_w);
        }
    }
}

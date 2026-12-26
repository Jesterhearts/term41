use std::sync::Arc;

use config41::CursorShape;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::frame_state::FrameCursor;
use renderer41::layout::FrameLayout;
use renderer41::layout::TextCursor;
use renderer41::layout::row_hidden_by_sticky_prompt;
use renderer41::layout::snapshot_row_clip_bottom;
use renderer41::layout::snapshot_row_y_edges;
use renderer41::layout::text_cursor;
use renderer41::paint::ImageCoverage;
use renderer41::paint::block_cursor_columns;
use renderer41::paint::cell_background_spans;
use renderer41::paint::gutter_fill_bg_for_col0;
use renderer41::paint::pixel_edge;
use renderer41::paint::resolve_painted_row_cell;
use renderer41::paint::visible_row_cols;
use renderer41::text::GlyphRaster;
use renderer41::text::drcs_context;
use renderer41::text::place_terminal_glyph;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use super::alpha::SurfaceAlpha;
use super::glyph_cache::GlyphCache;
use super::raster::GlyphBlit;
use super::raster::blit_tinted_glyph_region;
use super::raster::fill_rect_replace_rgba;
use super::raster::fill_rect_rgba;
#[cfg(test)]
use super::raster::pack_rgb;
use super::raster::rect_from_edges;
use super::raster::rect_i32;
use super::shaped_rows::ShapedRows;

pub(super) struct RowPaint<'a> {
    pub(super) snap: &'a TermSnapshot,
    pub(super) rows: &'a [Arc<RowSnapshot>],
    pub(super) layout: &'a FrameLayout,
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) has_wallpaper: bool,
    pub(super) surface_alpha: SurfaceAlpha,
}

pub(super) struct VisibleCursor {
    shape: CursorShape,
    text: TextCursor,
}

impl VisibleCursor {
    pub(super) fn new(
        snap: &TermSnapshot,
        cursor: FrameCursor,
    ) -> Self {
        Self {
            shape: cursor.shape,
            text: text_cursor(snap, cursor.row, cursor.col),
        }
    }
}

struct DrawableRow<'a> {
    row: &'a RowSnapshot,
    top: f32,
    nominal_bottom: f32,
    bottom: f32,
    cell_w: f32,
    visible_cols: u32,
    block_cursor: Option<(u32, u32)>,
}

fn drawable_rows<'a>(
    paint: &'a RowPaint<'_>,
    cursor: Option<&'a VisibleCursor>,
) -> impl Iterator<Item = DrawableRow<'a>> {
    let RowPaint {
        snap,
        rows,
        layout,
        height,
        ..
    } = *paint;
    let surface_bottom = height as f32;
    let block_cursor = cursor.filter(|cursor| cursor.shape == CursorShape::Block);
    rows.iter().filter_map(move |row| {
        if row_hidden_by_sticky_prompt(row, snap, layout) {
            return None;
        }
        let index = row.screen_row;
        let (top, nominal_bottom) = snapshot_row_y_edges(index, snap, layout);
        let clip_bottom = snapshot_row_clip_bottom(index, snap, layout, surface_bottom);
        // Shifted rows can fall below the status row.
        if pixel_edge(top) >= pixel_edge(clip_bottom) {
            return None;
        }
        Some(DrawableRow {
            row,
            top,
            nominal_bottom,
            bottom: nominal_bottom.min(clip_bottom),
            cell_w: layout.cell_w * f32::from(row.line_attr.text_layout().0.columns_per_cell()),
            visible_cols: visible_row_cols(snap, row),
            block_cursor: block_cursor
                .and_then(|cursor| cursor.text.column_on_row(index, cursor.shape))
                .map(|col| (index, col)),
        })
    })
}

pub(super) fn paint_backgrounds(
    buffer: &mut [u32],
    paint: &RowPaint<'_>,
    cursor: Option<&VisibleCursor>,
    deep_image_coverage: &ImageCoverage,
) {
    let RowPaint {
        snap,
        layout,
        width,
        height,
        has_wallpaper,
        surface_alpha,
        ..
    } = *paint;
    let bg_alpha = surface_alpha.bg_alpha();
    let gutter_w = layout.gutter_px;
    for drawable in drawable_rows(paint, cursor).filter(|drawable| !drawable.row.block_separator) {
        let DrawableRow {
            row,
            top,
            bottom,
            cell_w,
            visible_cols,
            block_cursor,
            ..
        } = drawable;
        let index = row.screen_row;
        let coverage = deep_image_coverage.for_row(top, bottom);
        let cursor_columns = block_cursor_columns(row, index, block_cursor);
        for col in 0..visible_cols {
            let painted =
                resolve_painted_row_cell(snap, row, col, cursor_columns.as_ref(), has_wallpaper);
            if col == 0
                && gutter_w > 0.0
                && let Some(gutter_bg) =
                    gutter_fill_bg_for_col0(snap, row, index, block_cursor, has_wallpaper)
            {
                let fill = renderer41::paint::background_paint(gutter_bg, bg_alpha, has_wallpaper);
                fill_rect_replace_rgba(
                    buffer,
                    width,
                    height,
                    rect_from_edges(0., top, gutter_w, bottom),
                    fill.color,
                    fill.alpha,
                    surface_alpha,
                );
            }
            for span in cell_background_spans(
                snap,
                row,
                index,
                col,
                &painted,
                has_wallpaper,
                (layout.gutter_px, cell_w, width as f32),
            ) {
                span.paint_rects(
                    (top, bottom),
                    bg_alpha,
                    has_wallpaper,
                    coverage,
                    |rect, fill| {
                        fill_rect_replace_rgba(
                            buffer,
                            width,
                            height,
                            rect_from_edges(rect.left, rect.top, rect.right, rect.bottom),
                            fill.color,
                            fill.alpha,
                            surface_alpha,
                        );
                    },
                );
            }
        }
    }
}

pub(super) fn paint_content(
    buffer: &mut [u32],
    paint: &RowPaint<'_>,
    cursor: Option<&VisibleCursor>,
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    shaped: &mut ShapedRows,
    blink_off: bool,
    rapid_blink_off: bool,
) {
    let RowPaint {
        snap,
        layout,
        width,
        height,
        has_wallpaper,
        surface_alpha,
        ..
    } = *paint;
    shaped.begin_frame(snap, font_system);
    let drcs = Some(drcs_context(snap));
    for drawable in drawable_rows(paint, cursor) {
        let DrawableRow {
            row,
            top,
            nominal_bottom,
            bottom,
            cell_w,
            visible_cols,
            block_cursor,
        } = drawable;
        if row.block_separator {
            let (x, y, w, h) = renderer41::decorations::block_separator_span(snap, top, layout);
            fill_rect_rgba(
                buffer,
                width,
                height,
                rect_i32(x, y, w, h),
                renderer41::paint::block_separator_foreground(snap, has_wallpaper),
                72,
                surface_alpha,
            );
            continue;
        }
        paint_decorations(buffer, paint, &drawable, blink_off, rapid_blink_off);
        let glyphs = shaped.glyphs(
            font_system,
            snap,
            row,
            visible_cols,
            block_cursor,
            blink_off,
            rapid_blink_off,
        );
        let blit_height = height.min(pixel_edge(bottom).max(0) as usize);
        for glyph in glyphs {
            let request = glyph.raster_request(drcs);
            let raster_scale = request.raster_scale;
            let raster = glyph_cache.get_or_rasterize(font_system, request);
            let Some(placement) = place_terminal_glyph(
                glyph,
                GlyphRaster {
                    size: [raster.width, raster.height],
                    bearing: [raster.bearing_x, raster.bearing_y],
                    ink_rows: raster.ink_rows,
                    is_color: raster.is_color,
                },
                raster_scale,
                (top, nominal_bottom),
                cell_w,
                layout,
                font_system.cell_height(),
            ) else {
                continue;
            };
            blit_tinted_glyph_region(
                buffer,
                width,
                blit_height,
                GlyphBlit {
                    x: placement.x,
                    y: placement.y,
                    sample_bounds: placement.sample_bounds,
                    sampling: placement.sampling,
                    shear: placement.shear,
                },
                &raster,
                glyph.fg,
                surface_alpha,
            );
        }
    }
}

fn paint_decorations(
    buffer: &mut [u32],
    paint: &RowPaint<'_>,
    drawable: &DrawableRow<'_>,
    blink_off: bool,
    rapid_blink_off: bool,
) {
    let RowPaint {
        snap,
        layout,
        width,
        height,
        has_wallpaper,
        surface_alpha,
        ..
    } = *paint;
    let DrawableRow {
        row,
        top,
        bottom,
        cell_w,
        visible_cols,
        block_cursor,
        ..
    } = *drawable;
    let cursor_columns = block_cursor_columns(row, row.screen_row, block_cursor);
    for col in 0..visible_cols {
        let attrs = row.attrs[col as usize];
        if attrs.contains(CellAttrs::HIDDEN)
            || (!attrs.intersects(
                CellAttrs::UNDERLINE_MASK | CellAttrs::OVERLINE | CellAttrs::STRIKETHROUGH,
            ) && !row.has_link[col as usize])
        {
            continue;
        }
        if renderer41::decorations::decorations_hidden_by_blink(
            snap,
            attrs,
            blink_off,
            rapid_blink_off,
        ) {
            continue;
        }
        let cell_x = layout.gutter_px + col as f32 * cell_w;
        let painted =
            resolve_painted_row_cell(snap, row, col, cursor_columns.as_ref(), has_wallpaper);
        renderer41::decorations::cell_decoration_spans(
            snap,
            row,
            col as usize,
            (cell_x, top, cell_w, layout.cell_h),
            painted.fg.color,
            |(x, y, w, h), color| {
                // The decoration's nominal height can round past the shared row
                // edge.
                fill_rect_rgba(
                    buffer,
                    width,
                    height,
                    rect_from_edges(x, y.max(top), x + w, (y + h).min(bottom)),
                    color,
                    painted.fg.alpha,
                    surface_alpha,
                );
            },
        );
    }
}

pub(super) fn paint_cursor_overlay(
    buffer: &mut [u32],
    paint: &RowPaint<'_>,
    cursor: Option<&VisibleCursor>,
) {
    let Some(cursor) = cursor.filter(|cursor| cursor.shape != CursorShape::Block) else {
        return;
    };
    let RowPaint {
        snap,
        layout,
        width,
        height,
        surface_alpha,
        ..
    } = *paint;
    let VisibleCursor { shape, text } = cursor;
    for DrawableRow {
        row, top, bottom, ..
    } in drawable_rows(paint, None)
    {
        let Some(col) = text.column_on_row(row.screen_row, *shape) else {
            continue;
        };
        let Some(([x, y, w, h], color)) =
            renderer41::paint::bar_cursor_rect(snap, row, col, *shape, layout, (top, bottom))
        else {
            continue;
        };
        fill_rect_rgba(
            buffer,
            width,
            height,
            rect_from_edges(x, y, x + w, y + h),
            color.color,
            color.alpha,
            surface_alpha,
        );
    }
}

#[cfg(test)]
mod tests {
    use palette::Srgb;
    use terminal41::ColorSource;
    use terminal41::LineAttr;

    use super::super::tests::test_snapshot;
    use super::*;

    fn layout(
        cell_w: f32,
        cell_h: f32,
    ) -> FrameLayout {
        FrameLayout {
            cell_w,
            cell_h,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        }
    }

    fn visible_cursor(
        snap: &TermSnapshot,
        shape: CursorShape,
    ) -> VisibleCursor {
        let (row, col) = snap.cursor.unwrap();
        VisibleCursor::new(snap, FrameCursor { row, col, shape })
    }

    #[test]
    fn decoration_pass_keeps_links_and_independent_line_styles() {
        let mut snap = test_snapshot(5, 1, &[0]);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.fg.fill(Srgb::new(255, 255, 255));
        row.has_link[1] = true;
        row.attrs[2] = CellAttrs::OVERLINE;
        row.attrs[3] = CellAttrs::STRIKETHROUGH;
        row.has_link[4] = true;
        row.attrs[4] = CellAttrs::HIDDEN;
        let layout = layout(8.0, 16.0);
        let paint = RowPaint {
            snap: &snap,
            rows: &snap.rows,
            layout: &layout,
            width: 40,
            height: 16,
            has_wallpaper: false,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        let mut pixels = [0; 40 * 16];
        let drawable = drawable_rows(&paint, None).next().unwrap();
        paint_decorations(&mut pixels, &paint, &drawable, false, false);
        for (y, line) in pixels.as_chunks::<40>().0.iter().enumerate() {
            for (col, cell) in line.as_chunks::<8>().0.iter().enumerate() {
                let drawn = matches!((col, y), (1, 15) | (2, 0) | (3, 7));
                assert_eq!(*cell, [if drawn { 0xffffff } else { 0 }; 8]);
            }
        }
    }

    #[test]
    fn fractional_osc66_decoration_pixels_follow_vertical_alignment() {
        const WIDTH: usize = 32;
        const HEIGHT: usize = 32;
        for (alignment, top) in [(0, 0), (2, 8), (1, 16)] {
            let mut term = terminal41::test_support::TestTerm::new(4, 2, 10, 16, 8);
            term.process(
                format!("\x1b[38;2;255;0;0;4;9;53m\x1b]66;s=2:n=1:d=2:v={alignment};A\x07")
                    .as_bytes(),
            );
            let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let snap = snapshots.read();
            let layout = layout(8.0, 16.0);
            let paint = RowPaint {
                snap,
                rows: &snap.rows,
                layout: &layout,
                width: WIDTH,
                height: HEIGHT,
                has_wallpaper: false,
                surface_alpha: SurfaceAlpha::Opaque,
            };
            let mut pixels = [0; WIDTH * HEIGHT];
            for drawable in drawable_rows(&paint, None) {
                paint_decorations(&mut pixels, &paint, &drawable, false, false);
            }
            for (line, scanline) in pixels.as_chunks::<WIDTH>().0.iter().enumerate() {
                let expected = if [top, top + 7, top + 15].contains(&line) {
                    0xff0000
                } else {
                    0
                };
                assert_eq!(scanline[..16], [expected; 16], "v={alignment}, y={line}");
                assert_eq!(scanline[16..], [0; 16]);
            }
        }
    }

    #[test]
    fn decoration_pixels_follow_the_text_blink_phase() {
        let mut snap = test_snapshot(3, 1, &[0]);
        let row = Arc::make_mut(&mut snap.rows[0]);
        let decorations =
            CellAttrs::SINGLE_UNDERLINE | CellAttrs::OVERLINE | CellAttrs::STRIKETHROUGH;
        row.attrs.copy_from_slice(&[
            decorations | CellAttrs::BLINK,
            decorations | CellAttrs::RAPID_BLINK,
            decorations,
        ]);
        row.fg.fill(Srgb::new(255, 255, 255));
        let layout = layout(8.0, 16.0);
        let paint = RowPaint {
            snap: &snap,
            rows: &snap.rows,
            layout: &layout,
            width: 24,
            height: 16,
            has_wallpaper: false,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut glyph_cache = GlyphCache::new();
        for (slow_off, rapid_off) in [(true, false), (false, true)] {
            let mut pixels = [0; 24 * 16];
            paint_content(
                &mut pixels,
                &paint,
                None,
                &mut fonts,
                &mut glyph_cache,
                &mut ShapedRows::default(),
                slow_off,
                rapid_off,
            );
            for line in [0, 7, 15] {
                for (col, off) in [slow_off, rapid_off, false].into_iter().enumerate() {
                    let start = line * 24 + col * 8;
                    let expected = if off { 0 } else { 0xffffff };
                    assert_eq!(pixels[start..start + 8], [expected; 8]);
                }
            }
        }
    }

    #[test]
    fn fractional_row_underlines_and_cursor_bars_stop_at_the_next_row() {
        const WIDTH: usize = 16;
        const HEIGHT: usize = 753;
        const ROWS: u32 = 36;
        let mut snap = test_snapshot(2, ROWS, &[17, 18]);
        snap.cursor = Some((17, 1));
        std::sync::Arc::make_mut(&mut snap.palette).cursor = Some(Srgb::new(0, 255, 0));
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::SINGLE_UNDERLINE;
        row.fg[0] = Srgb::new(255, 0, 0);
        let next_row = Arc::make_mut(&mut snap.rows[1]);
        next_row.bg.fill(Srgb::new(0, 0, 255));
        next_row.bg_source.fill(ColorSource::Direct);
        let pitch = FrameLayout::snapshot_row_pitch(20, true, HEIGHT as u32, &snap);
        let layout = FrameLayout {
            tab_bar_h: 30.0,
            ..layout(8.0, pitch)
        };
        let paint = RowPaint {
            snap: &snap,
            rows: &snap.rows,
            layout: &layout,
            width: WIDTH,
            height: HEIGHT,
            has_wallpaper: false,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut glyph_cache = GlyphCache::new();
        let mut pixels = [0; WIDTH * HEIGHT];
        paint_backgrounds(&mut pixels, &paint, None, &ImageCoverage::default());
        paint_content(
            &mut pixels,
            &paint,
            None,
            &mut fonts,
            &mut glyph_cache,
            &mut ShapedRows::default(),
            false,
            false,
        );
        let scanlines = pixels.as_chunks::<WIDTH>().0;
        assert_eq!(scanlines[390][..8], [0xff0000; 8]);
        assert_eq!(scanlines[391], [0x0000ff; WIDTH]);

        for shape in [CursorShape::Beam, CursorShape::Underline] {
            let mut pixels = pixels;
            let cursor = visible_cursor(&snap, shape);
            paint_cursor_overlay(&mut pixels, &paint, Some(&cursor));
            let scanlines = pixels.as_chunks::<WIDTH>().0;
            assert_eq!(scanlines[390][8], 0x00ff00, "{shape:?}");
            assert_eq!(scanlines[391], [0x0000ff; WIDTH], "{shape:?}");
        }
    }

    #[test]
    fn kitty_alpha_blends_with_wallpaper_or_black() {
        let mut term = terminal41::test_support::TestTerm::new(2, 1, 0, 1, 1);
        term.process(b"\x1b]21;transparent_background_color1=red@0.5;transparent_background_color2=blue@0\x07\x1b[48;2;255;0;0m \x1b[48;2;0;0;255m ");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let layout = layout(1., 1.);
        for (has_background_image, expected) in
            [(false, [0x800000, 0]), (true, [0x807f00, 0x00ff00])]
        {
            let mut buffer = [0x00ff00; 2];
            let paint = RowPaint {
                snap: output.output_buffer(),
                rows: &output.output_buffer().rows,
                layout: &layout,
                width: 2,
                height: 1,
                has_wallpaper: has_background_image,
                surface_alpha: SurfaceAlpha::Opaque,
            };
            paint_backgrounds(&mut buffer, &paint, None, &ImageCoverage::default());
            assert_eq!(buffer, expected);
        }
    }

    #[test]
    fn last_column_block_cursor_leaves_the_margins_background_visible() {
        let mut snap = test_snapshot(2, 1, &[0]);
        snap.cursor = Some((0, 1));
        std::sync::Arc::make_mut(&mut snap.palette).cursor = Some(Srgb::new(255, 0, 0));
        let layout = layout(4.0, 1.0);
        for (has_background_image, explicit, right_color) in [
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
                ColorSource::Direct
            } else {
                ColorSource::Default
            };
            let mut buffer = [0x00ff00; 10];
            let paint = RowPaint {
                snap: &snap,
                rows: &snap.rows,
                layout: &layout,
                width: 10,
                height: 1,
                has_wallpaper: has_background_image,
                surface_alpha: SurfaceAlpha::Opaque,
            };
            let cursor = visible_cursor(&snap, CursorShape::Block);
            paint_backgrounds(
                &mut buffer,
                &paint,
                Some(&cursor),
                &ImageCoverage::default(),
            );
            assert_eq!(&buffer[4..8], &[0xff0000; 4]);
            assert_eq!(&buffer[8..10], &[right_color; 2]);
        }
    }

    #[test]
    fn resize_with_same_column_count_paints_the_extra_pixel() {
        let mut snap = test_snapshot(2, 1, &[0]);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.bg[0] = Srgb::new(255, 0, 0);
        row.bg[1] = Srgb::new(0, 0, 255);
        let layout = layout(4.0, 1.0);
        for width in [8, 9, 10, 11] {
            let mut buffer = vec![0; width];
            let paint = RowPaint {
                snap: &snap,
                rows: &snap.rows,
                layout: &layout,
                width,
                height: 1,
                has_wallpaper: false,
                surface_alpha: SurfaceAlpha::Opaque,
            };
            paint_backgrounds(&mut buffer, &paint, None, &ImageCoverage::default());
            assert_eq!(&buffer[..4], &[0xff0000; 4]);
            assert!(buffer[4..].iter().all(|pixel| *pixel == 0x0000ff));
        }
    }

    #[test]
    fn bar_cursor_uses_double_width_cell_geometry_and_foreground() {
        let mut snap = test_snapshot(4, 1, &[0]);
        snap.cursor = Some((0, 1));
        std::sync::Arc::make_mut(&mut snap.palette).cursor = None;
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.line_attr = LineAttr::DoubleWidth;
        row.fg[1] = Srgb::new(0, 255, 0);
        let layout = layout(8.0, 16.0);
        let mut buffer = [0; 32 * 16];
        let paint_bar = |buffer: &mut [u32], snap: &TermSnapshot, shape| {
            let paint = RowPaint {
                snap,
                rows: &snap.rows,
                layout: &layout,
                width: 32,
                height: 16,
                has_wallpaper: false,
                surface_alpha: SurfaceAlpha::Opaque,
            };
            let cursor = visible_cursor(snap, shape);
            paint_cursor_overlay(buffer, &paint, Some(&cursor));
        };
        paint_bar(&mut buffer, &snap, CursorShape::Beam);
        assert_eq!(&buffer[16..18], &[0x00ff00; 2]);
        assert_eq!(buffer[8], 0);
        std::sync::Arc::make_mut(&mut snap.palette).cursor = Some(Srgb::new(255, 0, 0));
        paint_bar(&mut buffer, &snap, CursorShape::Underline);
        assert_eq!(&buffer[15 * 32 + 16..], &[0xff0000; 16]);
    }

    #[test]
    fn sized_text_cursor_paints_the_rows_covered_by_each_shape() {
        const WIDTH: usize = 40;
        const HEIGHT: usize = 48;
        const CURSOR_RGB: u32 = 0xff0000;
        let mut term = terminal41::test_support::TestTerm::new(5, 3, 10, 16, 8);
        term.process(b"\x1b[1;2H\x1b]66;s=2;A\x07\x1b[2;3H");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.output_buffer().as_ref().clone();
        assert_eq!(snap.cursor, Some((1, 2)));
        std::sync::Arc::make_mut(&mut snap.palette).cursor = Some(Srgb::new(255, 0, 0));
        let layout = layout(8.0, 16.0);
        let paint = RowPaint {
            snap: &snap,
            rows: &snap.rows,
            layout: &layout,
            width: WIDTH,
            height: HEIGHT,
            has_wallpaper: false,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        let background = pack_rgb(snap.palette.bg);

        for (shape, x, y) in [
            (CursorShape::Block, 8..24, 0..32),
            (CursorShape::Beam, 8..10, 0..32),
            (CursorShape::Underline, 8..24, 30..32),
        ] {
            let cursor = visible_cursor(&snap, shape);
            let mut pixels = [background; WIDTH * HEIGHT];
            paint_backgrounds(
                &mut pixels,
                &paint,
                Some(&cursor),
                &ImageCoverage::default(),
            );
            paint_cursor_overlay(&mut pixels, &paint, Some(&cursor));

            for (line, scanline) in pixels.as_chunks::<WIDTH>().0.iter().enumerate() {
                for (column, &pixel) in scanline.iter().enumerate() {
                    let expected = if x.contains(&column) && y.contains(&line) {
                        CURSOR_RGB
                    } else {
                        background
                    };
                    assert_eq!(pixel, expected, "{shape:?} at ({column}, {line})");
                }
            }
        }
    }

    #[test]
    fn reverse_video_cursor_bars_change_the_painted_pixels() {
        let mut snap = test_snapshot(1, 1, &[0]);
        snap.cursor = Some((0, 0));
        std::sync::Arc::make_mut(&mut snap.palette).cursor = None;
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::REVERSE;
        row.fg[0] = Srgb::new(255, 0, 0);
        row.bg[0] = Srgb::new(0, 0, 255);
        let layout = layout(8.0, 16.0);
        let paint = RowPaint {
            snap: &snap,
            rows: &snap.rows,
            layout: &layout,
            width: 8,
            height: 16,
            has_wallpaper: false,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            let off = [0xff0000; 8 * 16];
            let mut on = off;
            let cursor = visible_cursor(&snap, shape);
            paint_cursor_overlay(&mut on, &paint, Some(&cursor));
            assert_ne!(on, off);
            assert!(on.contains(&0x0000ff));
        }
    }
}

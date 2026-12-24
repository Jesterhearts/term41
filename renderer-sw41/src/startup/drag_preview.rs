use std::collections::BTreeMap;

use config41::CursorShape;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::paint::ChromeLabelSpec;
use renderer41::paint::background_paint;
use renderer41::paint::block_cursor_columns;
use renderer41::paint::resolve_painted_row_cell;
use renderer41::paint::terminal_base_paint;
use renderer41::paint::visible_row_cols;
use renderer41::text::truncate_label;
use terminal41::TermSnapshot;
use utils41::blend_colors;

use super::overlays::OverlayPainter;
use super::raster::fill_rect;
use super::raster::pack_rgb;
use super::tab_bar::paint_chrome_label;

const WIDTH: usize = 144;
const TITLE_HEIGHT: usize = 22;
const WINDOW_HEIGHT: usize = 104;
const POINTER_INSET: usize = 13;

pub struct DragPreviewImage {
    pub rgba: Vec<u8>,
    pub width: u16,
    pub height: u16,
}

pub struct DragPreviewImages {
    pub tab: DragPreviewImage,
    pub window: DragPreviewImage,
}

/// Make a small title card and a thumbnail of the tab's visible terminal.
/// At this scale, colored marks give a clearer overview than tiny glyphs.
pub fn drag_preview(
    fonts: &mut FontSystem,
    snap: &TermSnapshot,
    include_pointer: bool,
) -> DragPreviewImages {
    let palette = &snap.palette;
    let border = pack_rgb(blend_colors(palette.bg, palette.fg, 0.45));
    let header = pack_rgb(blend_colors(palette.bg, palette.fg, 0.15));
    let mut pixels = vec![border; WIDTH * WINDOW_HEIGHT];
    fill_rect(
        &mut pixels,
        WIDTH,
        WINDOW_HEIGHT,
        1,
        1,
        WIDTH as i32 - 2,
        TITLE_HEIGHT as i32 - 2,
        header,
    );

    let text_width = ((WIDTH - 14) / fonts.cell_width().max(1) as usize).max(1);
    let title = snap
        .current_title
        .as_deref()
        .filter(|title| !title.is_empty())
        .unwrap_or("Shell");
    let title = truncate_label(fonts, CellAttrs::empty(), title, text_width);
    let title_y = (TITLE_HEIGHT.saturating_sub(fonts.cell_height() as usize) / 2) as f32;
    let fitted_height = Some(fonts.cell_height() as f32);
    paint_chrome_label(
        &mut OverlayPainter::new(
            fonts,
            &mut super::glyph_cache::GlyphCache::new(),
            &mut pixels,
            (WIDTH, TITLE_HEIGHT),
        ),
        &title,
        ChromeLabelSpec {
            attrs: CellAttrs::empty(),
            x: 7.0,
            y: title_y,
            centered_width: None,
            fitted_height,
        },
        palette.fg,
    );
    let tab = preview_image(&pixels, TITLE_HEIGHT, include_pointer);
    paint_terminal_thumbnail(&mut pixels, snap);
    DragPreviewImages {
        tab,
        window: preview_image(&pixels, WINDOW_HEIGHT, include_pointer),
    }
}

fn paint_terminal_thumbnail(
    pixels: &mut [u32],
    snap: &TermSnapshot,
) {
    const LEFT: usize = 3;
    const TOP: usize = TITLE_HEIGHT + 2;
    const COLS: usize = WIDTH - 2 * LEFT;
    const ROWS: usize = WINDOW_HEIGHT - TOP - 3;
    let base = background_paint(terminal_base_paint(snap), 255, false).color;
    fill_rect(
        pixels,
        WIDTH,
        WINDOW_HEIGHT,
        1,
        TITLE_HEIGHT as i32 - 1,
        WIDTH as i32 - 2,
        (WINDOW_HEIGHT - TITLE_HEIGHT) as i32,
        pack_rgb(base),
    );
    let source_cols = u64::from(snap.viewport_cols.max(1));
    let source_rows = u64::from(snap.total_rows.max(1));
    let block_cursor = snap
        .cursor
        .filter(|_| snap.cursor_style.shape == CursorShape::Block);
    let block_offset = renderer41::layout::terminal_block_y_offset_rows(&snap.rows, snap);
    let mut display_rows = BTreeMap::new();
    for row in &snap.rows {
        let display_row =
            renderer41::layout::snapshot_display_row(row.screen_row, snap, block_offset);
        display_rows.entry(u64::from(display_row)).or_insert(row);
    }
    let row_units = ROWS as u64;
    for y in 0..ROWS {
        let pixel_top = y as u64 * source_rows;
        let pixel_bottom = pixel_top + source_rows;
        let first_row = pixel_top / row_units;
        let last_row = (pixel_bottom - 1) / row_units;
        let start = (TOP + y) * WIDTH + LEFT;
        let mut marked = [false; COLS];

        // Sample the background at the pixel's top-left corner. Give priority
        // to the first text mark intersecting the pixel, in row and column
        // order.
        for (&display_row, row) in display_rows.range(first_row..=last_row) {
            let covers_text_mark = pixel_bottom > display_row * row_units + row_units / 3;
            if display_row != first_row && !covers_text_mark {
                continue;
            }
            let visible_cols = visible_row_cols(snap, row) as usize;
            let columns_per_cell = u64::from(row.line_attr.text_layout().0.columns_per_cell());
            let column_units = COLS as u64 * columns_per_cell;
            let cursor_columns = block_cursor_columns(row, row.screen_row, block_cursor);
            for (x, marked) in marked.iter_mut().enumerate() {
                let pixel_left = x as u64 * source_cols;
                let first_col = (pixel_left / column_units) as usize;
                if first_col >= visible_cols {
                    break;
                }
                if *marked {
                    continue;
                }
                let pixel_right = pixel_left + source_cols;
                let end_col = (pixel_right.div_ceil(column_units) as usize).min(visible_cols);
                let mark_col = if covers_text_mark {
                    (first_col..end_col).find(|&col| !row.cells[col].trim().is_empty())
                } else {
                    None
                };
                if display_row != first_row && mark_col.is_none() {
                    continue;
                }
                let col = mark_col.unwrap_or(first_col);
                let cell =
                    resolve_painted_row_cell(snap, row, col as u32, cursor_columns.as_ref(), false);
                let bg = cell
                    .fill_bg
                    .map_or(base, |fill| background_paint(fill, 255, false).color);
                let color = if mark_col.is_some() {
                    blend_colors(bg, cell.fg.color, 0.72 * f32::from(cell.fg.alpha) / 255.)
                } else {
                    bg
                };
                pixels[start + x] = pack_rgb(color);
                *marked = mark_col.is_some();
            }
        }
    }
}

fn preview_image(
    pixels: &[u32],
    height: usize,
    include_pointer: bool,
) -> DragPreviewImage {
    let width = WIDTH + POINTER_INSET;
    let mut rgba = vec![0; width * (height + POINTER_INSET) * 4];
    for (y, row) in pixels
        .as_chunks::<WIDTH>()
        .0
        .iter()
        .take(height)
        .enumerate()
    {
        let start = ((y + POINTER_INSET) * width + POINTER_INSET) * 4;
        for (&rgb, pixel) in row.iter().zip(rgba[start..].as_chunks_mut::<4>().0) {
            pixel.copy_from_slice(&[(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255]);
        }
    }
    if include_pointer {
        paint_pointer(&mut rgba, width);
    }
    DragPreviewImage {
        rgba,
        width: width as u16,
        height: (height + POINTER_INSET) as u16,
    }
}

fn paint_pointer(
    rgba: &mut [u8],
    width: usize,
) {
    for (y, row) in [
        "#........",
        "##.......",
        "#+#......",
        "#++#.....",
        "#+++#....",
        "#++++#...",
        "#+++++#..",
        "#++++++#.",
        "#+++#####",
        "#+#++#...",
        "##.#++#..",
        "#..#++#..",
        "....##...",
    ]
    .iter()
    .enumerate()
    {
        for (x, pixel) in row.bytes().enumerate() {
            let value = match pixel {
                b'#' => 24,
                b'+' => 248,
                _ => continue,
            };
            let idx = (y * width + x) * 4;
            rgba[idx..idx + 4].copy_from_slice(&[value, value, value, 255]);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::tests::test_snapshot;
    use super::*;

    #[test]
    fn only_block_cursors_invert_the_thumbnail_cell() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = terminal41::test_support::TestTerm::new(2, 1, 0, 16, 8);
        term.process(b"X\r");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut render = |sequence: &[u8]| {
            term.process(sequence);
            terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
            drag_preview(&mut fonts, output.read(), false).window.rgba
        };

        let hidden = render(b"\x1b[?25l");
        let block = render(b"\x1b[?25h\x1b[2 q");
        assert_ne!(block, hidden);
        assert_eq!(render(b"\x1b[4 q"), hidden, "underline");
        assert_eq!(render(b"\x1b[6 q"), hidden, "beam");
    }

    #[test]
    fn reverse_video_thumbnail_paints_resolved_base_in_empty_space() {
        let mut term = terminal41::test_support::TestTerm::new(2, 2, 0, 16, 8);
        term.process(
            b"\x1b]10;#ff0000\x07\x1b]11;#0000ff\x07\
              \x1b]21;transparent_background_color1=red@0.5\x07\x1b[?5h",
        );
        let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = snapshots.output_buffer().as_ref().clone();
        snap.cursor = None;
        snap.rows.truncate(1);
        let mut pixels = [0; WIDTH * WINDOW_HEIGHT];
        paint_terminal_thumbnail(&mut pixels, &snap);

        let top = TITLE_HEIGHT + 2;
        let bottom = WINDOW_HEIGHT - 4;
        assert_eq!(pixels[bottom * WIDTH + 3], 0x800000, "sampled cell");
        assert_eq!(pixels[top * WIDTH + 1], 0x800000, "left padding");
        assert_eq!(pixels[top * WIDTH + 3], 0x800000, "missing row");
    }

    #[test]
    fn downsampling_keeps_text_on_the_last_row() {
        let bottom = WINDOW_HEIGHT - 3;
        let thumbnail_rows = (bottom - TITLE_HEIGHT - 2) as u32;
        let rows = thumbnail_rows + 1;
        let mut snap = test_snapshot(2, rows, &(0..rows).collect::<Vec<_>>());
        snap.cursor = None;
        Arc::make_mut(snap.rows.last_mut().unwrap()).cells[0] = "x".into();
        let mut pixels = vec![0; WIDTH * WINDOW_HEIGHT];
        paint_terminal_thumbnail(&mut pixels, &snap);

        let mark = pack_rgb(blend_colors(snap.palette.bg, snap.palette.fg, 0.72));
        assert_eq!(pixels[(bottom - 1) * WIDTH + 3], mark);
        assert_eq!(pixels[(bottom - 2) * WIDTH + 3], pack_rgb(snap.palette.bg));
    }

    #[test]
    fn downsampling_keeps_text_in_the_last_column() {
        let first_x = POINTER_INSET + 3;
        let last_x = POINTER_INSET + WIDTH - 4;
        let y = POINTER_INSET + WINDOW_HEIGHT - 4;
        let columns = (last_x - first_x + 2) as u32;
        let mut fonts = FontSystem::embedded(16.0, 1);
        for (attr, columns_per_cell) in [
            (terminal41::LineAttr::Normal, 1),
            (terminal41::LineAttr::DoubleWidth, 2),
        ] {
            let mut snap = test_snapshot(columns * columns_per_cell, 1, &[0]);
            snap.cursor = None;
            let row = Arc::make_mut(&mut snap.rows[0]);
            row.line_attr = attr;
            row.cells[columns as usize - 1] = "x".into();

            let image = drag_preview(&mut fonts, &snap, false).window;
            let pixel = |x| {
                let offset = (y * usize::from(image.width) + x) * 4;
                &image.rgba[offset..offset + 4]
            };
            let bg = snap.palette.bg;
            let mark = blend_colors(bg, snap.palette.fg, 0.72);
            assert_eq!(pixel(last_x - 1), &[bg.red, bg.green, bg.blue, 255]);
            assert_eq!(
                pixel(last_x),
                &[mark.red, mark.green, mark.blue, 255],
                "{attr:?}"
            );
        }
    }

    #[test]
    fn one_pixel_source_rows_keep_their_text_marks() {
        let top = TITLE_HEIGHT + 2;
        let bottom = WINDOW_HEIGHT - 3;
        let thumbnail_rows = (bottom - top) as u32;
        for rows in [thumbnail_rows - 1, thumbnail_rows, thumbnail_rows + 1] {
            let mut snap = test_snapshot(2, rows, &(0..rows).collect::<Vec<_>>());
            snap.cursor = None;
            for row in &mut snap.rows {
                Arc::make_mut(row).cells[0] = "x".into();
            }
            let mut pixels = vec![0; WIDTH * WINDOW_HEIGHT];
            paint_terminal_thumbnail(&mut pixels, &snap);

            let bg = pack_rgb(snap.palette.bg);
            let mark = pack_rgb(blend_colors(snap.palette.bg, snap.palette.fg, 0.72));
            for y in top..bottom {
                assert_eq!(pixels[y * WIDTH + 3], mark, "{rows} rows, y = {y}");
                assert_eq!(pixels[(y + 1) * WIDTH - 4], bg, "{rows} rows, y = {y}");
            }
        }
    }
}

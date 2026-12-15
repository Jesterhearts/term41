use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::paint::resolve_painted_cell;
use renderer41::paint::visible_row_cols;
use renderer41::text::truncate_label;
use terminal41::TermSnapshot;
use utils41::blend_colors;

use super::raster::fill_rect;
use super::raster::pack_rgb;
use super::tab_bar::paint_tab_label;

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

    let text_width = ((WIDTH - 14) / fonts.cell_width.max(1) as usize).max(1);
    let title = snap
        .current_title
        .as_deref()
        .filter(|title| !title.is_empty())
        .unwrap_or("Shell");
    let title = truncate_label(fonts, CellAttrs::empty(), title, text_width);
    let title_y = (TITLE_HEIGHT.saturating_sub(fonts.cell_height as usize) / 2) as f32;
    paint_tab_label(
        fonts,
        &mut super::GlyphCache::new(),
        &mut pixels,
        WIDTH,
        TITLE_HEIGHT,
        &title,
        CellAttrs::empty(),
        7.0,
        None,
        title_y,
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
    fill_rect(
        pixels,
        WIDTH,
        WINDOW_HEIGHT,
        1,
        TITLE_HEIGHT as i32 - 1,
        WIDTH as i32 - 2,
        (WINDOW_HEIGHT - TITLE_HEIGHT) as i32,
        pack_rgb(snap.palette.bg),
    );
    let source_cols = snap.viewport_cols.max(1) as usize;
    let source_rows = snap.total_rows.max(1) as usize;
    let block_offset = renderer41::layout::terminal_block_y_offset_rows(&snap.rows, snap);
    for y in 0..ROWS {
        let source_y = y * source_rows;
        let display_row = (source_y / ROWS) as u32;
        let Some(row) = snap.rows.iter().find(|row| {
            renderer41::layout::snapshot_display_row(row.screen_row, snap, block_offset)
                == display_row
        }) else {
            continue;
        };
        // Show a mark if the pixel reaches the lower two thirds of the row.
        let covers_text_mark = source_y % ROWS + source_rows > ROWS / 3;
        let visible_cols = visible_row_cols(snap, row) as usize;
        let columns_per_cell = usize::from(row.line_attr.text_layout().0.columns_per_cell());
        for x in 0..COLS {
            let col = x * source_cols / (COLS * columns_per_cell);
            if col >= visible_cols {
                break;
            }
            let cell =
                resolve_painted_cell(snap, row, row.screen_row, col as u32, snap.cursor, false);
            let bg = cell.fill_bg.map_or(snap.palette.bg, |fill| {
                renderer41::paint::background_paint(fill, 255, false).color
            });
            let color = if covers_text_mark && !row.cells[col].trim().is_empty() {
                blend_colors(bg, cell.fg.color, 0.72 * f32::from(cell.fg.alpha) / 255.)
            } else {
                bg
            };
            pixels[(TOP + y) * WIDTH + LEFT + x] = pack_rgb(color);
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

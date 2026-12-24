use std::borrow::Cow;

use palette::Srgb;

use crate::ColorPalette;
use crate::DecColorState;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::color::ColorSource;
use crate::dec::color::DEC_COLOR_TABLE_SIZE;
use crate::dec::color::DEFAULT_TEXT_BG_INDEX;
use crate::dec::color::table_color;

/// Screen-only readers can resolve retained colors even between PTY slices.
#[derive(Debug)]
pub(crate) struct RowPalette {
    palette: ColorPalette,
    table: [Srgb<u8>; DEC_COLOR_TABLE_SIZE],
}

impl RowPalette {
    fn resolve(
        &self,
        color: Srgb<u8>,
        source: ColorSource,
        default: Srgb<u8>,
    ) -> Srgb<u8> {
        match source {
            ColorSource::Default => default,
            ColorSource::Indexed(index) => self.palette.indexed_color(index),
            ColorSource::Dec(index) => self.table[index as usize],
            ColorSource::Direct => color,
        }
    }

    pub(crate) fn text_fg(
        &self,
        color: Srgb<u8>,
        source: ColorSource,
    ) -> Srgb<u8> {
        self.resolve(color, source, self.palette.fg)
    }

    fn text_bg(
        &self,
        color: Srgb<u8>,
        source: ColorSource,
    ) -> Srgb<u8> {
        self.resolve(color, source, self.palette.bg)
    }

    fn status_fg(
        &self,
        color: Srgb<u8>,
        source: ColorSource,
    ) -> Srgb<u8> {
        self.resolve(color, source, self.palette.status_line_fg())
    }

    fn status_bg(
        &self,
        color: Srgb<u8>,
        source: ColorSource,
    ) -> Srgb<u8> {
        self.resolve(color, source, self.palette.status_line_bg())
    }
}

pub(crate) fn apply_palette_to_screens(
    active: &mut Screen,
    stash: &mut Screen,
    palette: &ColorPalette,
    dec_color: &DecColorState,
) {
    for screen in [active, stash] {
        apply_screen_palette(screen, palette, dec_color);
        sync_screen_erase_defaults(screen, dec_color);
    }
}

pub(crate) fn apply_screen_palette(
    screen: &mut Screen,
    new_palette: &ColorPalette,
    dec_color: &DecColorState,
) {
    let updated = RowPalette {
        palette: new_palette.clone(),
        table: dec_color.table,
    };
    let remap = match &mut screen.row_palette {
        Some(current) => {
            **current = updated;
            current
        }
        None => screen.row_palette.insert(Box::new(updated)),
    };
    screen.palette_generation = screen
        .palette_generation
        .checked_add(1)
        .expect("palette generation exhausted");
    screen.palette_rows_dirty = true;
    screen.archive.invalidate_kitty_anchors();
    screen.grid.default_fg = new_palette.fg;
    screen.grid.default_fg_source = ColorSource::Default;
    screen.grid.default_bg = new_palette.bg;
    screen.grid.default_bg_source = ColorSource::Default;
    screen.pen.fg = remap.text_fg(screen.pen.fg, screen.pen.fg_index);
    screen.pen.bg = remap.text_bg(screen.pen.bg, screen.pen.bg_index);
    screen.pen.underline_color = screen
        .pen
        .underline_color
        .map(|color| remap.text_fg(color, screen.pen.underline_index));
    if let Some(saved) = screen.saved_cursor.as_mut() {
        saved.pen.fg = remap.text_fg(saved.pen.fg, saved.pen.fg_index);
        saved.pen.bg = remap.text_bg(saved.pen.bg, saved.pen.bg_index);
        saved.pen.underline_color = saved
            .pen
            .underline_color
            .map(|color| remap.text_fg(color, saved.pen.underline_index));
    }
    if let Some(status) = screen.status_line.as_mut() {
        status.pen.fg = remap.status_fg(status.pen.fg, status.pen.fg_index);
        status.pen.bg = remap.status_bg(status.pen.bg, status.pen.bg_index);
        status.pen.underline_color = status
            .pen
            .underline_color
            .map(|color| remap.status_fg(color, status.pen.underline_index));
    }
}

pub(crate) fn sync_screen_erase_defaults(
    screen: &mut Screen,
    dec_color: &DecColorState,
) {
    let (background, source) = if dec_color.erase_to_screen {
        (
            table_color(dec_color, DEFAULT_TEXT_BG_INDEX),
            ColorSource::Dec(DEFAULT_TEXT_BG_INDEX),
        )
    } else {
        (screen.pen.bg, screen.pen.bg_index)
    };
    screen.grid.default_bg = background;
    screen.grid.default_bg_source = source;
}

/// Refresh only the live page of each buffer. Scrollback and inactive pages
/// keep their source indices and resolve into the reader's copy on demand.
pub(crate) fn flush_palette_rows(terminal: &mut crate::Terminal) {
    let total = terminal.viewport.rows + super::status_line_rows(&terminal.active);
    for screen in [&mut terminal.active, &mut terminal.stash] {
        if !std::mem::take(&mut screen.palette_rows_dirty) {
            continue;
        }
        let viewport = Viewport {
            rows: total.saturating_sub(super::status_line_rows(screen)),
            ..terminal.viewport
        };
        let len = screen.grid.rows.len();
        let start = super::screen_viewport(screen, &viewport).top_index(len);
        let end = len.min(start + viewport.rows as usize);
        let remap = screen.row_palette.as_deref().expect("dirty palette");
        for row in screen.grid.rows.range_mut(start..end) {
            remap_row_palette_colors(row, remap, false);
            row.palette_generation = screen.palette_generation;
        }
        if let Some(status) = screen.status_line.as_mut() {
            remap_row_palette_colors(&mut status.row, remap, true);
            status.row.palette_generation = screen.palette_generation;
        }
    }
}

pub(crate) fn resolved_row<'a>(
    screen: &Screen,
    row: &'a Row,
    status: bool,
) -> Cow<'a, Row> {
    if row.palette_generation == screen.palette_generation {
        return Cow::Borrowed(row);
    }
    let mut resolved = row.clone();
    remap_row_palette_colors(
        &mut resolved,
        screen.row_palette.as_deref().expect("changed palette"),
        status,
    );
    resolved.palette_generation = screen.palette_generation;
    Cow::Owned(resolved)
}

pub(crate) fn resolve_snapshot(
    screen: &Screen,
    row: &Row,
    snapshot: &mut crate::RowSnapshot,
) {
    if row.palette_generation != screen.palette_generation {
        let palette = screen.row_palette.as_deref().expect("changed palette");
        resolve_colors(
            palette,
            false,
            (&mut snapshot.fg, &snapshot.fg_source),
            (&mut snapshot.bg, &snapshot.bg_source),
            (&mut snapshot.underline_color, &snapshot.underline_source),
        );
    }
}

fn remap_row_palette_colors(
    row: &mut crate::Row,
    remap: &RowPalette,
    status_line: bool,
) {
    row.invalidate_kitty_placeholders();
    resolve_colors(
        remap,
        status_line,
        (&mut row.fg, &row.fg_index),
        (&mut row.bg, &row.bg_index),
        (&mut row.underline_color, &row.underline_index),
    );
}

fn resolve_colors(
    remap: &RowPalette,
    status_line: bool,
    (fg, fg_index): (&mut [Srgb<u8>], &[ColorSource]),
    (bg, bg_index): (&mut [Srgb<u8>], &[ColorSource]),
    (underline, underline_index): (&mut [Option<Srgb<u8>>], &[ColorSource]),
) {
    let (default_fg, default_bg) = if status_line {
        (
            remap.palette.status_line_fg(),
            remap.palette.status_line_bg(),
        )
    } else {
        (remap.palette.fg, remap.palette.bg)
    };
    for (color, index) in fg.iter_mut().zip(fg_index) {
        *color = remap.resolve(*color, *index, default_fg);
    }
    for (color, index) in bg.iter_mut().zip(bg_index) {
        *color = remap.resolve(*color, *index, default_bg);
    }
    for (color, index) in underline.iter_mut().zip(underline_index) {
        *color = color.map(|color| remap.resolve(color, *index, default_fg));
    }
}

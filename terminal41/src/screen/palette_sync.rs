use std::borrow::Cow;

use palette::Srgb;

use crate::ColorPalette;
use crate::DecColorState;
use crate::Row;
use crate::Screen;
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
pub(crate) fn flush_palette_rows(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &super::Viewport,
) {
    let total = viewport.rows + super::status_line_rows(active);
    for screen in [active, stash] {
        if !std::mem::take(&mut screen.palette_rows_dirty) {
            continue;
        }
        let viewport = super::viewport_for_screen(screen, viewport, total);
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
    status: bool,
    fg: &mut [Srgb<u8>],
    bg: &mut [Srgb<u8>],
    underline: &mut [Option<Srgb<u8>>],
) {
    if row.palette_generation == screen.palette_generation {
        return;
    }
    let palette = screen.row_palette.as_deref().expect("changed palette");
    let (default_fg, default_bg) = defaults(palette, status);
    for (((fg, bg), underline), meta) in fg.iter_mut().zip(bg).zip(underline).zip(&row.meta) {
        *fg = palette.resolve(*fg, meta.fg_index(), default_fg);
        *bg = palette.resolve(*bg, meta.bg_index(), default_bg);
        *underline =
            underline.map(|color| palette.resolve(color, meta.underline_index(), default_fg));
    }
}

fn remap_row_palette_colors(
    row: &mut Row,
    remap: &RowPalette,
    status: bool,
) {
    row.invalidate_kitty_placeholders();
    let (fg, bg) = defaults(remap, status);
    for meta in &mut row.meta {
        meta.fg = remap.resolve(meta.fg, meta.fg_index(), fg);
        meta.bg = remap.resolve(meta.bg, meta.bg_index(), bg);
        meta.underline_color = meta
            .underline_color
            .map(|color| remap.resolve(color, meta.underline_index(), fg));
    }
}

fn defaults(
    remap: &RowPalette,
    status: bool,
) -> (Srgb<u8>, Srgb<u8>) {
    if status {
        (
            remap.palette.status_line_fg(),
            remap.palette.status_line_bg(),
        )
    } else {
        (remap.palette.fg, remap.palette.bg)
    }
}

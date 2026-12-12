use config41::ColorPalette;
use config41::CursorShape;
use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;
use terminal41::ColorSource;
use terminal41::DecColorLookupTable;
use terminal41::LineAttr;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use crate::layout::FrameLayout;
use crate::layout::snapshot_row_y;
use crate::text::blend;
use crate::text::resolve_cell_colors;

mod tab_bar;

pub use tab_bar::ChromeRect;
pub use tab_bar::TAB_SPARK_INTERVAL;
pub use tab_bar::TabBarButtonVisual;
pub use tab_bar::TabBarLayout;
pub use tab_bar::TabBarPlan;
pub use tab_bar::TabBarRegion;
pub use tab_bar::TabTooltip;
pub use tab_bar::TabVisual;
pub use tab_bar::WindowButtonVisual;
pub use tab_bar::activity_animates;
pub use tab_bar::build_tab_bar_layout;
pub use tab_bar::build_tab_bar_plan;
pub use tab_bar::centered_ink_origin_x;
pub use tab_bar::dragged_tab_rects;
pub use tab_bar::fitted_ink_origin_y;
pub use tab_bar::label_glyph_span;
pub use tab_bar::shape_chrome_label;
pub use tab_bar::tab_bar_rects;
pub use tab_bar::tab_drop_slot_index;
pub use tab_bar::tab_title_offset;
pub use tab_bar::tab_tooltip_y;

pub struct PaintedCell {
    pub fg: Srgb<u8>,
    pub base_fg: Srgb<u8>,
    pub fill_bg: Option<Srgb<u8>>,
    pub fill_is_block_cursor: bool,
}

pub fn blink_animation_enabled(
    snap: &TermSnapshot,
    attrs: CellAttrs,
) -> bool {
    if !attrs.intersects(CellAttrs::BLINK | CellAttrs::RAPID_BLINK) {
        return false;
    }
    match snap.dec_color.lookup_table {
        DecColorLookupTable::AlternateWithAttrs => snap.dec_color.alternate_blink_text,
        DecColorLookupTable::Alternate => false,
        _ => true,
    }
}

pub fn underline_style_for_render(
    snap: &TermSnapshot,
    underline: CellAttrs,
) -> CellAttrs {
    match snap.dec_color.lookup_table {
        DecColorLookupTable::AlternateWithAttrs if snap.dec_color.alternate_underline_text => {
            underline & CellAttrs::UNDERLINE_MASK
        }
        DecColorLookupTable::AlternateWithAttrs | DecColorLookupTable::Alternate => {
            CellAttrs::empty()
        }
        _ => underline & CellAttrs::UNDERLINE_MASK,
    }
}

pub(crate) fn bold_glyph_enabled(snap: &TermSnapshot) -> bool {
    snap.dec_color.lookup_table != DecColorLookupTable::Alternate
}

pub fn status_line_label_row(
    text: &str,
    palette: &ColorPalette,
) -> RowSnapshot {
    let cells = crate::text::chrome_cells(text, usize::MAX);
    let len = cells.len();
    RowSnapshot {
        screen_row: 0,
        generation: 0,
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        fg: vec![palette.status_line_fg; len],
        bg: vec![palette.status_line_bg; len],
        fg_source: vec![ColorSource::Direct; len],
        bg_source: vec![ColorSource::Direct; len],
        attrs: vec![CellAttrs::default(); len],
        selected: vec![false; len],
        matched: vec![false; len],
        active_match: vec![false; len],
        cells,
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
        has_link: vec![false; len],
        underline_color: vec![None; len],
        prompt_start: false,
    }
}

pub fn local_status_line_row(
    text: &str,
    cols: u32,
    screen_row: u32,
    generation: u64,
    palette: &ColorPalette,
) -> RowSnapshot {
    let cols = cols as usize;
    RowSnapshot {
        screen_row,
        generation,
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        fg: vec![palette.status_line_fg; cols],
        bg: vec![palette.status_line_bg; cols],
        fg_source: vec![ColorSource::Direct; cols],
        bg_source: vec![ColorSource::Direct; cols],
        attrs: vec![CellAttrs::default(); cols],
        selected: vec![false; cols],
        matched: vec![false; cols],
        active_match: vec![false; cols],
        cells: {
            let mut cells = crate::text::chrome_cells(text, cols);
            cells.resize(cols, SmolStr::new_inline(" "));
            cells
        },
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
        has_link: vec![false; cols],
        underline_color: vec![None; cols],
        prompt_start: false,
    }
}

pub fn row_paintable_cols(row: &RowSnapshot) -> usize {
    [
        row.cells.len(),
        row.attrs.len(),
        row.fg.len(),
        row.bg.len(),
        row.fg_source.len(),
        row.bg_source.len(),
        row.underline_color.len(),
        row.has_link.len(),
    ]
    .into_iter()
    .min()
    .unwrap_or(0)
}

pub fn visible_row_cols(
    snap: &TermSnapshot,
    row: &RowSnapshot,
) -> u32 {
    let display_cols = row.line_attr.display_cols(snap.viewport_cols);
    display_cols.min(row_paintable_cols(row) as u32)
}

/// Fill the right margin when there is not enough room for another column.
pub fn cell_background_width(
    left: f32,
    cell_width: f32,
    surface_width: f32,
) -> f32 {
    let remaining = surface_width - left;
    if remaining < 2.0 * cell_width {
        remaining.max(0.0)
    } else {
        cell_width
    }
}

pub struct CellBackgroundSpan {
    pub left: f32,
    pub right: f32,
    pub color: Srgb<u8>,
    pub is_block_cursor: bool,
}

/// The right margin inherits the cell background but lies outside the cursor.
pub fn cell_background_spans(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    col: u32,
    painted: &PaintedCell,
    has_background_image: bool,
    (left, cell_width, surface_width): (f32, f32, f32),
) -> impl Iterator<Item = CellBackgroundSpan> + use<> {
    let right = left + cell_background_width(left, cell_width, surface_width);
    let cursor_right = right.min(left + cell_width);
    let (cell_right, margin) = if painted.fill_is_block_cursor && cursor_right < right {
        let underlying = resolve_painted_cell(snap, snap_row, row, col, None, has_background_image);
        (
            cursor_right,
            underlying.fill_bg.map(|color| CellBackgroundSpan {
                left: cursor_right,
                right,
                color,
                is_block_cursor: false,
            }),
        )
    } else {
        (right, None)
    };
    let cell = painted.fill_bg.map(|color| CellBackgroundSpan {
        left,
        right: cell_right,
        color,
        is_block_cursor: painted.fill_is_block_cursor,
    });
    [cell, margin].into_iter().flatten()
}

pub fn terminal_base_background(snap: &TermSnapshot) -> Srgb<u8> {
    if snap.screen_reverse {
        snap.palette.fg
    } else {
        snap.palette.bg
    }
}

pub fn block_separator_foreground(
    snap: &TermSnapshot,
    has_wallpaper: bool,
) -> Srgb<u8> {
    if snap.screen_reverse && !has_wallpaper {
        snap.palette.bg
    } else {
        snap.palette.fg
    }
}

pub fn resolve_painted_cell(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    col: u32,
    block_cursor: Option<(u32, u32)>,
    has_background_image: bool,
) -> PaintedCell {
    let selected = snap_row
        .selected
        .get(col as usize)
        .copied()
        .unwrap_or(false);
    let matched = snap_row.matched.get(col as usize).copied().unwrap_or(false);
    let active_match = snap_row
        .active_match
        .get(col as usize)
        .copied()
        .unwrap_or(false);
    let cell_attrs = snap_row.attrs[col as usize];
    let block_cursor_here = block_cursor.is_some_and(|(cursor_row, cursor_col)| {
        cursor_row == row && text_columns(snap_row, cursor_col).contains(&col)
    });
    let (base_fg, base_bg, background_source) = resolve_dec_color_cell(
        snap,
        &snap_row.fg[col as usize],
        &snap_row.bg[col as usize],
        snap_row.fg_source[col as usize],
        snap_row.bg_source[col as usize],
        cell_attrs,
    );
    let fg = if active_match {
        base_fg
    } else if selected {
        snap.palette.selection_fg.unwrap_or(base_bg)
    } else if block_cursor_here {
        snap.palette.cursor_text.unwrap_or(base_bg)
    } else if matched {
        base_bg
    } else {
        base_fg
    };
    let fill_bg = if active_match {
        Some(blend(base_fg, base_bg, 0.5))
    } else if selected {
        Some(snap.palette.selection_bg.unwrap_or(base_fg))
    } else if block_cursor_here {
        snap.palette.cursor.or_else(|| {
            if cell_attrs.contains(CellAttrs::HIDDEN) {
                default_cursor_color(snap, snap_row, col as usize)
            } else {
                Some(base_fg)
            }
        })
    } else if matched {
        Some(base_fg)
    } else if has_background_image
        && background_source == ColorSource::Default
        && base_bg == snap.palette.bg
    {
        None
    } else {
        Some(base_bg)
    };

    PaintedCell {
        fg,
        base_fg,
        fill_bg,
        fill_is_block_cursor: block_cursor_here && !active_match && !selected,
    }
}

/// Gutter marker color for a successful, failed, or unfinished command.
pub fn gutter_marker_rgb(exit_status: Option<i32>) -> [u8; 3] {
    match exit_status {
        Some(0) => [80, 200, 120],
        Some(_) => [220, 80, 80],
        None => [140, 140, 140],
    }
}

pub fn gutter_fill_bg_for_col0(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    block_cursor: Option<(u32, u32)>,
    has_background_image: bool,
) -> Option<Srgb<u8>> {
    let block_cursor = if block_cursor == Some((row, 0)) {
        None
    } else {
        block_cursor
    };
    resolve_painted_cell(snap, snap_row, row, 0, block_cursor, has_background_image).fill_bg
}

pub struct TextCursor {
    pub rows: std::ops::Range<i32>,
    pub col: u32,
    pub width: u32,
}

fn text_columns(
    row: &RowSnapshot,
    col: u32,
) -> std::ops::Range<u32> {
    if let Some(slice) = row.sized_text_at(col as usize) {
        return slice.col as u32..(slice.col + slice.width) as u32;
    }
    let anchor = if col > 0
        && row
            .cells
            .get(col as usize)
            .is_some_and(|cell| cell.is_empty())
        && row
            .cells
            .get(col as usize - 1)
            .is_some_and(|cell| !cell.is_empty() && cell != " ")
    {
        col - 1
    } else {
        col
    };
    let wide = row
        .cells
        .get(anchor as usize)
        .is_some_and(|cell| !cell.is_empty() && cell != " ")
        && row
            .cells
            .get(anchor as usize + 1)
            .is_some_and(|cell| cell.is_empty());
    anchor..anchor + 1 + u32::from(wide)
}

pub fn text_cursor(
    snap: &TermSnapshot,
    row: u32,
    col: u32,
) -> TextCursor {
    let snap_row = snap
        .rows
        .get(row as usize)
        .filter(|snap_row| snap_row.screen_row == row && !snap_row.sticky_prompt);
    let slice = snap_row.and_then(|snap_row| snap_row.sized_text_at(col as usize));
    if let Some(slice) = slice {
        let top = row as i32 - i32::from(slice.row_offset);
        TextCursor {
            rows: top..top + i32::from(slice.size.rows()),
            col: slice.col as u32,
            width: slice.width as u32,
        }
    } else {
        let columns = snap_row.map_or(col..col + 1, |row| text_columns(row, col));
        TextCursor {
            rows: row as i32..row as i32 + 1,
            col: columns.start,
            width: columns.end - columns.start,
        }
    }
}

/// The visible slice of a beam or underline on a single snapshot row.
pub fn bar_cursor_rect(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    column: u32,
    shape: CursorShape,
    layout: &FrameLayout,
) -> Option<([f32; 4], Srgb<u8>)> {
    if row.block_separator || row.sticky_prompt {
        return None;
    }
    let cell_width = crate::layout::physical_cell_width(row, layout);
    let x = layout.gutter_px + column as f32 * cell_width;
    let y = snapshot_row_y(row.screen_row, snap, layout);
    let height = layout.cell_h;
    let rect = match shape {
        CursorShape::Block => return None,
        CursorShape::Beam => [x, y, (cell_width * 0.12).max(2.0), height],
        CursorShape::Underline => {
            let thickness = (height * 0.12).max(2.0);
            let columns = row
                .sized_text_at(column as usize)
                .map_or(1, |slice| slice.width);
            [
                x,
                y + height - thickness,
                cell_width * columns as f32,
                thickness,
            ]
        }
    };
    let color = snap
        .palette
        .cursor
        .or_else(|| default_cursor_color(snap, row, column as usize))?;
    Some((rect, color))
}

fn default_cursor_color(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    col: usize,
) -> Option<Srgb<u8>> {
    let (fg, _, _) = resolve_dec_color_cell(
        snap,
        row.fg.get(col)?,
        row.bg.get(col)?,
        *row.fg_source.get(col)?,
        *row.bg_source.get(col)?,
        *row.attrs.get(col)? - CellAttrs::HIDDEN,
    );
    Some(fg)
}

fn resolve_dec_color_cell(
    snap: &TermSnapshot,
    raw_fg: &Srgb<u8>,
    raw_bg: &Srgb<u8>,
    raw_fg_source: ColorSource,
    raw_bg_source: ColorSource,
    attrs: CellAttrs,
) -> (Srgb<u8>, Srgb<u8>, ColorSource) {
    let mut color_attrs = attrs;
    let mut fg = *raw_fg;
    let mut bg = *raw_bg;
    let (mut fg_source, mut bg_source) = (raw_fg_source, raw_bg_source);
    let default_colored = raw_fg_source == ColorSource::Default
        && raw_bg_source == ColorSource::Default
        && *raw_fg == snap.palette.fg
        && *raw_bg == snap.palette.bg;
    let mut recolored_by_alternate_lookup = false;

    match snap.dec_color.lookup_table {
        DecColorLookupTable::AlternateWithAttrs | DecColorLookupTable::Alternate
            if default_colored =>
        {
            let assignment = terminal41::dec_alternate_assignment_for_style(&snap.dec_color, attrs);
            fg = terminal41::dec_table_color(&snap.dec_color, assignment.fg);
            bg = terminal41::dec_table_color(&snap.dec_color, assignment.bg);
            fg_source = ColorSource::Dec(assignment.fg);
            bg_source = ColorSource::Dec(assignment.bg);
            color_attrs.remove(CellAttrs::REVERSE);
            recolored_by_alternate_lookup = true;
        }
        _ => {}
    }

    if color_attrs.contains(CellAttrs::REVERSE) != snap.screen_reverse {
        std::mem::swap(&mut fg_source, &mut bg_source);
    }
    if color_attrs.contains(CellAttrs::HIDDEN) {
        fg_source = bg_source;
    }
    let (mut fg, mut bg) = resolve_cell_colors(&fg, &bg, color_attrs, snap.screen_reverse);

    if snap.dec_color.lookup_table == DecColorLookupTable::Mono {
        fg = grayscale(fg);
        bg = grayscale(bg);
    } else if attrs.contains(CellAttrs::BOLD) && !recolored_by_alternate_lookup {
        fg = brighten_basic_color(fg, fg_source, &snap.dec_color).unwrap_or(fg);
        if snap.dec_color.bold_blink_affects_background {
            bg = brighten_basic_color(bg, bg_source, &snap.dec_color).unwrap_or(bg);
        }
    }

    (fg, bg, bg_source)
}

fn brighten_basic_color(
    color: Srgb<u8>,
    source: ColorSource,
    state: &terminal41::DecColorState,
) -> Option<Srgb<u8>> {
    match source {
        ColorSource::Indexed(index @ 0..=7) | ColorSource::Dec(index @ 0..=7) => {
            return (terminal41::dec_table_color(state, index) == color)
                .then(|| terminal41::dec_table_color(state, index + 8));
        }
        ColorSource::Indexed(_) | ColorSource::Dec(_) | ColorSource::Direct => return None,
        ColorSource::Default => {}
    }
    for idx in 0..8u8 {
        if terminal41::dec_table_color(state, idx) == color {
            return Some(terminal41::dec_table_color(state, idx + 8));
        }
    }
    None
}

fn grayscale(color: Srgb<u8>) -> Srgb<u8> {
    let luma = (0.299 * color.red as f32 + 0.587 * color.green as f32 + 0.114 * color.blue as f32)
        .round()
        .clamp(0.0, 255.0) as u8;
    Srgb::new(luma, luma, luma)
}

#[cfg(test)]
mod tests {
    use config41::CursorStyle;

    use super::*;

    fn test_snapshot(dec_color: terminal41::DecColorState) -> TermSnapshot {
        let base = ColorPalette::default();
        let palette = ColorPalette {
            fg: terminal41::dec_table_color(&dec_color, dec_color.text.fg),
            bg: terminal41::dec_table_color(&dec_color, dec_color.text.bg),
            ..base
        };
        TermSnapshot {
            generation: 0,
            rows: Vec::new(),
            total_rows: 1,
            viewport_rows: 1,
            viewport_cols: 1,
            viewport_offset: 0,
            status_line_row: None,
            status_display: terminal41::StatusDisplayKind::None,
            drcs_glyphs: Default::default(),
            drcs_generation: 0,
            dec_color,
            palette,
            search_active: false,
            search: None,
            cursor: None,
            input_caret: None,
            cursor_style: CursorStyle::default(),
            screen_reverse: false,
            on_alt_screen: false,
            command_editor_hidden: false,
            mouse_tracking: terminal41::MouseTracking::Off,
            synchronized_update_active: false,
            synchronized_scene: None,
            current_title: None,
            activity: None,
            reset_cached_rows: true,
        }
    }

    fn test_row(palette: &ColorPalette) -> RowSnapshot {
        RowSnapshot {
            screen_row: 0,
            generation: 0,
            cells: vec![smol_str::SmolStr::new_inline("x")],
            attrs: vec![CellAttrs::BOLD],
            fg: vec![palette.fg],
            bg: vec![palette.bg],
            fg_source: vec![ColorSource::Default],
            bg_source: vec![ColorSource::Default],
            underline_color: vec![None],
            has_link: vec![false],
            line_attr: LineAttr::Normal,
            sized_text: Vec::new(),
            selected: vec![false],
            matched: vec![false],
            active_match: vec![false],
            prompt_start: false,
            exit_status: None,
            block_separator: false,
            sticky_prompt: false,
            selection_row: None,
        }
    }

    #[test]
    fn alternate_lookup_table_recolors_default_cell_by_attrs() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 3);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(
            painted.base_fg,
            terminal41::dec_table_color(&snap.dec_color, 2)
        );
        assert_eq!(
            painted.fill_bg,
            Some(terminal41::dec_table_color(&snap.dec_color, 3))
        );
    }

    #[test]
    fn alternate_lookup_preserves_equal_direct_colors() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 3);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let row = RowSnapshot {
            fg_source: vec![ColorSource::Direct],
            bg_source: vec![ColorSource::Direct],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, true);
        assert_eq!(painted.base_fg, snap.palette.fg);
        assert_eq!(painted.fill_bg, Some(snap.palette.bg));
    }

    #[test]
    fn bold_high_index_collision_does_not_brighten() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let snap = test_snapshot(dec);
        let basic = terminal41::dec_table_color(&snap.dec_color, 1);
        let row = RowSnapshot {
            fg: vec![basic],
            fg_source: vec![ColorSource::Indexed(196)],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(painted.base_fg, basic);
    }

    #[test]
    fn alternate_background_is_not_treated_as_transparent_default() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_assign_alternate_text_color(&mut dec, 1, 2, 0);
        terminal41::dec_select_lookup_table(&mut dec, 1);
        let snap = test_snapshot(dec);
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, true);
        assert_eq!(painted.fill_bg, Some(snap.palette.bg));
    }

    #[test]
    fn mono_lookup_table_grayscales_colors() {
        let mut dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        terminal41::dec_select_lookup_table(&mut dec, 0);
        let mut snap = test_snapshot(dec);
        snap.palette.fg = Srgb::new(255, 0, 0);
        snap.palette.bg = Srgb::new(0, 0, 255);
        let row = RowSnapshot {
            fg: vec![snap.palette.fg],
            bg: vec![snap.palette.bg],
            ..test_row(&snap.palette)
        };

        let painted = resolve_painted_cell(&snap, &row, 0, 0, None, false);
        assert_eq!(painted.base_fg.red, painted.base_fg.green);
        assert_eq!(painted.base_fg.green, painted.base_fg.blue);
        let fill = painted.fill_bg.expect("mono mode still fills the cell");
        assert_eq!(fill.red, fill.green);
        assert_eq!(fill.green, fill.blue);
    }

    #[test]
    fn block_cursor_uses_configured_cursor_text_color() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let mut snap = test_snapshot(dec);
        snap.palette.cursor_text = Some(Srgb::new(1, 2, 3));
        let row = test_row(&snap.palette);

        let painted = resolve_painted_cell(&snap, &row, 0, 0, Some((0, 0)), false);
        assert_eq!(painted.fg, Srgb::new(1, 2, 3));
    }

    #[test]
    fn default_block_cursor_remains_visible_over_concealed_text() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process(b"\x1b[8mABC\x1b[0m\r");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let snap = output.output_buffer();
        let row = &snap.rows[0];
        assert_eq!(snap.cursor, Some((0, 0)));
        assert_eq!(snap.palette.cursor, None);
        assert_eq!(row.cells[0], "A");

        let painted = resolve_painted_cell(snap, row, 0, 0, snap.cursor, false);
        assert!(painted.fill_is_block_cursor);
        assert_eq!(painted.fill_bg, Some(snap.palette.fg));
        assert_ne!(painted.fill_bg, Some(snap.palette.bg));
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            assert_eq!(
                painted.fill_bg,
                bar_cursor_rect(snap, row, 0, shape, &layout).map(|(_, color)| color)
            );
        }

        let mut fonts = font41::FontSystem::new(None, 16.0, 1);
        let glyphs =
            crate::text::collect_row_glyphs(&mut fonts, snap, row, 0, 3, snap.cursor, false, false);
        assert!(glyphs.is_empty());
    }

    #[test]
    fn block_cursor_fills_both_cells_of_a_wide_glyph_from_either_column() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process("\u{ff2d}".as_bytes());
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let snap = output.output_buffer();
        let row = &snap.rows[0];
        assert!(row.cells[1].is_empty());
        for cursor_col in [0, 1] {
            for col in [0, 1] {
                assert!(
                    resolve_painted_cell(snap, row, 0, col, Some((0, cursor_col)), false)
                        .fill_is_block_cursor
                );
            }
            assert!(
                !resolve_painted_cell(snap, row, 0, 2, Some((0, cursor_col)), false)
                    .fill_is_block_cursor
            );
        }
    }

    #[test]
    fn visible_row_cols_clamps_to_short_row_data() {
        let dec = terminal41::dec_color_state_from_palette(&ColorPalette::default());
        let mut snap = test_snapshot(dec);
        snap.viewport_cols = 2;
        let row = test_row(&snap.palette);

        assert_eq!(visible_row_cols(&snap, &row), 1);
    }
}

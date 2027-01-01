mod command_completion;
mod command_palette;
mod history_confirmation;
pub(crate) mod history_deletion;
mod image_tooltip;
mod permission_modal;
mod recording_popup;
mod toast;

pub use command_completion::CompletionPaint;
pub use command_completion::command_completion;
pub use command_completion::command_completion_popup_rect;
pub use command_palette::command_palette;
pub use command_palette::command_palette_can_accept;
pub use command_palette::command_palette_contains;
pub use command_palette::command_palette_row_at;
pub use command_palette::command_palette_row_truncated;
use font41::FontSystem;
use font41::attrs::CellAttrs;
pub use history_confirmation::history_confirmation_fits;
pub use history_confirmation::history_confirmation_modal;
pub use history_deletion::history_deletion;
pub use history_deletion::history_deletion_visible_rows;
pub use image_tooltip::image_tooltip;
use palette::Srgb;
pub use permission_modal::permission_modal;
pub use recording_popup::recording_popup;
pub(crate) use recording_popup::recording_popup_fits;
use smol_str::SmolStr;
use terminal41::SearchMode;
use terminal41::SearchResults;
use terminal41::TermSnapshot;
pub use toast::toast;
use unicode_segmentation::UnicodeSegmentation;

use crate::PreeditField;
use crate::card::CardPaint;
use crate::card::CardStyle;
use crate::card::card_item_paint;
use crate::card::card_paint;
use crate::layout::FrameLayout;

pub type ImeAnchor = (f32, f32, f32, f32);

fn columns(
    fonts: &mut FontSystem,
    grapheme: &str,
) -> usize {
    crate::text::label_columns(fonts, CellAttrs::empty(), grapheme)
}

fn cells(
    fonts: &mut FontSystem,
    text: &str,
    limit: usize,
) -> Vec<SmolStr> {
    crate::text::measured_cells(text, limit, |g| columns(fonts, g))
}

fn truncated_cells(
    fonts: &mut FontSystem,
    text: &str,
    limit: usize,
) -> Vec<SmolStr> {
    let label = crate::text::truncate_label(fonts, CellAttrs::empty(), text, limit);
    cells(fonts, &label, limit)
}

#[derive(Default)]
pub struct Overlay {
    pub rects: Vec<CardPaint>,
    pub labels: Vec<Label>,
    pub text_band: Option<(f32, f32)>,
    pub ime_anchor: Option<ImeAnchor>,
}

impl Overlay {
    /// Shift all geometry and anchors in this overlay by `(dx, dy)` pixels.
    pub fn translate(
        &mut self,
        dx: f32,
        dy: f32,
    ) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        for paint in &mut self.rects {
            paint.rect.0 += dx;
            paint.rect.1 += dy;
        }
        for label in &mut self.labels {
            label.translate(dx, dy);
        }
        if let Some((top, bottom)) = &mut self.text_band {
            *top += dy;
            *bottom += dy;
        }
        if let Some((x, y, _, _)) = &mut self.ime_anchor {
            *x += dx;
            *y += dy;
        }
    }
}

pub struct Label {
    pub cells: Vec<SmolStr>,
    pub x: f32,
    pub y: f32,
    pub color: Srgb<u8>,
    pub round_y_up: bool,
    pub text_band: Option<(f32, f32)>,
}

impl Label {
    pub fn translate(
        &mut self,
        dx: f32,
        dy: f32,
    ) {
        self.x += dx;
        self.y += dy;
        if let Some((top, bottom)) = &mut self.text_band {
            *top += dy;
            *bottom += dy;
        }
    }

    fn new(
        cells: Vec<SmolStr>,
        x: f32,
        y: f32,
        color: Srgb<u8>,
    ) -> Self {
        Self {
            cells,
            x,
            y,
            color,
            round_y_up: false,
            text_band: None,
        }
    }
}

pub(crate) fn menu_overlay<'a>(
    bounds: (f32, f32, f32, f32),
    text_x: f32,
    (cell_w, surface_w): (f32, f32),
    rows: impl Iterator<Item = (&'a str, (f32, f32, f32, f32), Srgb<u8>, bool)>,
    style: &CardStyle,
    fonts: &mut FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    overlay.card(bounds, style);
    let padding = text_x - bounds.0;
    let right = (bounds.0 + bounds.2).min(surface_w) - padding;
    let columns = ((right - text_x) / cell_w) as usize;
    for (text, rect, color, highlighted) in rows {
        if highlighted {
            overlay
                .rects
                .extend(card_item_paint(rect, style, style.highlight));
        }
        let (_, y, _, height) = rect;
        let mut label = Label::new(truncated_cells(fonts, text, columns), text_x, y, color);
        label.text_band = Some((y, y + height));
        overlay.labels.push(label);
    }
    overlay
}

impl Overlay {
    pub fn rect(
        &mut self,
        rect: (f32, f32, f32, f32),
        color: Srgb<u8>,
    ) {
        self.rects.push(CardPaint {
            rect,
            color,
            alpha: 255,
        });
    }

    fn card(
        &mut self,
        rect: (f32, f32, f32, f32),
        style: &CardStyle,
    ) {
        self.rects.extend(card_paint(rect, style));
    }

    fn item(
        &mut self,
        rect: (f32, f32, f32, f32),
        style: &CardStyle,
        color: Srgb<u8>,
    ) {
        self.rects.extend(card_item_paint(rect, style, color));
    }

    fn label(
        &mut self,
        cells: Vec<SmolStr>,
        x: f32,
        y: f32,
        color: Srgb<u8>,
    ) {
        self.labels.push(Label::new(cells, x, y, color));
    }

    fn centered_label(
        &mut self,
        cells: Vec<SmolStr>,
        panel: (f32, f32, f32, f32),
        y: f32,
        layout: &FrameLayout,
        color: Srgb<u8>,
    ) {
        let text_width = cells.len() as f32 * layout.cell_w;
        let x = panel.0 + (panel.2 - text_width) * 0.5;
        self.label(cells, x, y, color);
    }
}

pub fn search_bar_y(
    total_rows: u32,
    cell_height: f32,
    tab_bar_height: f32,
) -> std::ops::Range<f32> {
    let top = total_rows as f32 * cell_height + tab_bar_height;
    top..top + cell_height
}

struct QueryText<'a> {
    query: &'a str,
    query_width: usize,
    composition: Vec<SmolStr>,
    mark: Option<PreeditMark>,
    caret_col: usize,
}

fn trailing_columns<'a>(
    fonts: &mut FontSystem,
    text: &'a str,
    available: usize,
) -> (&'a str, usize) {
    let mut width = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let columns = columns(fonts, grapheme);
        if width + columns > available {
            break;
        }
        width += columns;
        start = index;
    }
    (&text[start..], width)
}

impl<'a> QueryText<'a> {
    fn new(
        query: &'a str,
        state: Option<&crate::PreeditState>,
        available: usize,
        fonts: &mut FontSystem,
    ) -> Self {
        let (composition, mark) = if let Some(state) = state {
            let end = state.text.len();
            let (offset, cells) = crate::text::preedit_window(
                &state.text,
                state.cursor.unwrap_or((end, end)),
                available,
                fonts,
            );
            let mark = preedit_mark(&cells, state.cursor, offset);
            (cells, mark)
        } else {
            (Vec::new(), None)
        };
        let (query, query_width) = trailing_columns(fonts, query, available - composition.len());
        let caret_col = query_width + mark.as_ref().map_or(composition.len(), |mark| mark.start);
        Self {
            query,
            query_width,
            composition,
            mark,
            caret_col,
        }
    }
}

struct QueryLine {
    x: f32,
    y: f32,
    right: f32,
    cols: usize,
}

impl QueryLine {
    fn paint(
        &self,
        overlay: &mut Overlay,
        query: &str,
        state: Option<&crate::PreeditState>,
        layout: &FrameLayout,
        color: Srgb<u8>,
        fonts: &mut FontSystem,
    ) {
        let field = QueryText::new(query, state, self.cols, fonts);
        let caret_x = (self.x + field.caret_col as f32 * layout.cell_w).min(self.right - 1.0);
        overlay.ime_anchor = Some((
            caret_x,
            self.y,
            layout.cell_w.min(self.right - caret_x),
            layout.cell_h,
        ));
        overlay.label(
            cells(fonts, field.query, field.query_width),
            self.x,
            self.y,
            color,
        );
        if state.is_some() {
            field.paint_preedit(overlay, self.x, self.y, self.right, layout);
        } else {
            overlay.rect(
                (caret_x, self.y + 2.0, 1.0, (layout.cell_h - 4.0).max(1.0)),
                color,
            );
        }
    }
}

impl QueryText<'_> {
    fn paint_preedit(
        self,
        overlay: &mut Overlay,
        x: f32,
        y: f32,
        right: f32,
        layout: &FrameLayout,
    ) {
        if self.composition.is_empty() {
            return;
        }
        paint_preedit(
            overlay,
            self.composition,
            self.mark,
            x + self.query_width as f32 * layout.cell_w,
            y,
            right,
            layout,
        );
    }
}

fn find_query<'a>(
    query: &'a str,
    mode: SearchMode,
    preedit: Option<&crate::PreeditState>,
    cols: usize,
    fonts: &mut FontSystem,
) -> Option<(&'static str, QueryText<'a>)> {
    let available = cols.checked_sub(1)?;
    let full_prefix = match mode {
        SearchMode::Literal => "Find: ",
        SearchMode::Regex => "Regex: ",
    };
    let compact_prefix = match mode {
        SearchMode::Literal => "",
        SearchMode::Regex => "/",
    };
    let composition = preedit.map_or("", |state| state.text.as_str());
    let trailing_width = if composition.is_empty() {
        query.graphemes(true).next_back().map(|g| columns(fonts, g))
    } else {
        Some(
            composition
                .graphemes(true)
                .take(available)
                .map(|g| columns(fonts, g))
                .sum::<usize>()
                .min(available),
        )
    };
    let prefix = match trailing_width {
        Some(width) if cols > full_prefix.len() + width => full_prefix,
        Some(width) if cols > compact_prefix.len() + width => compact_prefix,
        Some(_) => "",
        None => &full_prefix[..full_prefix.len().min(available)],
    };
    Some((
        prefix,
        QueryText::new(query, preedit, available - prefix.len(), fonts),
    ))
}

pub fn ime_anchor(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    preedit: Option<&crate::PreeditState>,
    fonts: &mut FontSystem,
) -> Option<ImeAnchor> {
    terminal_overlay(snap, layout, terminal_right(snap, layout), preedit, fonts).ime_anchor
}

fn resize_hint(
    layout: &FrameLayout,
    (surface_w, surface_h): (f32, f32),
    left: f32,
    hints: &[&str],
    fonts: &mut FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let available_h = surface_h - layout.tab_bar_h;
    if layout.cell_w <= 0.0 || layout.cell_h <= 0.0 || available_h < layout.cell_h {
        return overlay;
    }
    let available_w = surface_w - left;
    let columns = (available_w / layout.cell_w) as usize;
    let Some(text) = hints.iter().find(|hint| hint.len() <= columns) else {
        return overlay;
    };
    let line = cells(fonts, text, columns);
    let width = (line.len() + 2).min(columns) as f32 * layout.cell_w;
    let x = left + (available_w - width) * 0.5;
    let y = layout.tab_bar_h + (available_h - layout.cell_h) * 0.5;
    let panel = (x, y, width, layout.cell_h);
    let style = CardStyle::consent(layout.cell_h);
    overlay.card(panel, &style);
    overlay.centered_label(line, panel, y, layout, style.text);
    overlay.text_band = Some((y, y + layout.cell_h));
    overlay
}

pub fn terminal_overlay(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    width: f32,
    preedit_state: Option<&crate::PreeditState>,
    fonts: &mut FontSystem,
) -> Overlay {
    if snap.search_active {
        search_bar(
            snap,
            layout,
            width,
            preedit_state.filter(|state| state.field == PreeditField::Find),
            fonts,
        )
    } else if let Some(state) = preedit_state.filter(|state| state.field == PreeditField::Terminal)
    {
        terminal_preedit(snap, state, layout, width, fonts)
    } else {
        Overlay {
            ime_anchor: snap
                .input_caret
                .map(|caret| crate::layout::ime_cell_rect(snap, caret, layout)),
            ..Overlay::default()
        }
    }
}

pub fn search_bar(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    width: f32,
    preedit: Option<&crate::PreeditState>,
    fonts: &mut FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(search) = snap.search.as_ref() else {
        return overlay;
    };
    if layout.cell_w <= 0.0 {
        return overlay;
    }
    // A frozen snapshot can still have its original columns after the window
    // narrows.
    let cols = ((width / layout.cell_w).floor() as usize).min(snap.viewport_cols as usize);
    let Some((prefix, field)) = find_query(&search.query, search.mode, preedit, cols, fonts) else {
        return overlay;
    };
    let color = Srgb::new(220, 220, 220);
    let regex_color = Srgb::new(150, 210, 255);
    let error_color = Srgb::new(240, 128, 128);
    let warning_color = Srgb::new(240, 196, 108);
    let (counter, counter_color) = match search.results {
        SearchResults::Empty => (String::new(), color),
        SearchResults::Pending => ("  (searching...)".to_owned(), color),
        SearchResults::InvalidRegex => ("  (invalid regex)".to_owned(), error_color),
        SearchResults::Incomplete => ("  (search incomplete)".to_owned(), warning_color),
        SearchResults::NoMatch => ("  (no match)".to_owned(), color),
        SearchResults::Matches {
            active_idx,
            count,
            truncated: true,
        } => (format!("  ({}/{count}+)", active_idx + 1), color),
        SearchResults::Matches {
            active_idx,
            count,
            truncated: false,
        } => (format!("  ({}/{count})", active_idx + 1), color),
    };
    let caret_x = (prefix.len() + field.caret_col) as f32 * layout.cell_w;
    let y = search_bar_y(snap.total_rows, layout.cell_h, layout.tab_bar_h).start;
    overlay.ime_anchor = Some((caret_x, y, layout.cell_w, layout.cell_h));
    overlay.text_band = Some((y, y + layout.cell_h));
    overlay.rect((0.0, y, width, layout.cell_h), Srgb::new(24, 24, 32));
    let counter_col = prefix.len() + field.query_width + field.composition.len();
    let show_counter = field.query == search.query && counter_col + counter.len() <= cols;
    // When an error or warning status label is clipped in a narrow pane, tint
    // the query bar and caret with that status color so it stays
    // distinguishable from zero-match searches. When even the compact regex
    // prefix does not fit, tint the bar with the regex accent color.
    let bar_color = if !show_counter && counter_color != color {
        counter_color
    } else if search.mode == SearchMode::Regex && prefix.is_empty() {
        regex_color
    } else {
        color
    };
    let compact_regex_prefix =
        search.mode == SearchMode::Regex && prefix == "/" && bar_color == color;
    if compact_regex_prefix {
        // Tint the compact `/` prefix so regex mode stays distinct from a
        // literal query starting with `/`.
        overlay.label(cells(fonts, prefix, usize::MAX), 0.0, y, regex_color);
        let mut rest = field.query.to_owned();
        if show_counter && field.composition.is_empty() && counter_color == bar_color {
            rest.push_str(&counter);
        }
        if !rest.is_empty() {
            overlay.label(
                cells(fonts, &rest, usize::MAX),
                prefix.len() as f32 * layout.cell_w,
                y,
                bar_color,
            );
        }
    } else {
        let mut text = format!("{prefix}{}", field.query);
        if show_counter && field.composition.is_empty() && counter_color == bar_color {
            text.push_str(&counter);
        }
        overlay.label(cells(fonts, &text, usize::MAX), 0.0, y, bar_color);
    }
    if show_counter
        && !counter.is_empty()
        && (!field.composition.is_empty() || counter_color != bar_color)
    {
        overlay.label(
            cells(fonts, &counter, usize::MAX),
            counter_col as f32 * layout.cell_w,
            y,
            counter_color,
        );
    }
    if !field.composition.is_empty() {
        field.paint_preedit(
            &mut overlay,
            prefix.len() as f32 * layout.cell_w,
            y,
            width,
            layout,
        );
    } else if preedit.is_none() {
        overlay.rect(
            (
                caret_x,
                y + layout.cell_h * 0.1,
                (layout.cell_w * 0.1).max(1.0),
                layout.cell_h * 0.8,
            ),
            bar_color,
        );
    }
    overlay
}

pub fn preedit(
    snap: &TermSnapshot,
    preedit: &crate::PreeditState,
    layout: &FrameLayout,
    fonts: &mut FontSystem,
) -> Overlay {
    terminal_preedit(snap, preedit, layout, terminal_right(snap, layout), fonts)
}

fn terminal_right(
    snap: &TermSnapshot,
    layout: &FrameLayout,
) -> f32 {
    layout.gutter_px + snap.viewport_cols as f32 * layout.cell_w
}

fn terminal_preedit(
    snap: &TermSnapshot,
    preedit: &crate::PreeditState,
    layout: &FrameLayout,
    width: f32,
    fonts: &mut FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(caret) = snap.input_caret else {
        return overlay;
    };
    let (cursor_x, y, cursor_width, h) = crate::layout::ime_cell_rect(snap, caret, layout);
    let right = width.min(terminal_right(snap, layout));
    if right <= layout.gutter_px || layout.cell_w <= 0.0 {
        return overlay;
    }
    let cols = ((right - layout.gutter_px) / layout.cell_w).floor() as usize;
    let (offset, cells) =
        crate::text::preedit_window(&preedit.text, preedit.cursor.unwrap_or((0, 0)), cols, fonts);
    let full_cell_right = layout.gutter_px + cols as f32 * layout.cell_w;
    let last_start = if cells.is_empty() {
        (right - 1.0).max(layout.gutter_px)
    } else {
        full_cell_right - cells.len() as f32 * layout.cell_w
    };
    let x = cursor_x.min(last_start);
    let mark = preedit_mark(&cells, preedit.cursor, offset);
    let caret_x = paint_preedit(&mut overlay, cells, mark, x, y, right, layout);
    overlay.ime_anchor = Some((caret_x, y, cursor_width.min(right - caret_x), h));
    overlay
}

struct PreeditMark {
    start: usize,
    end: usize,
    collapsed: bool,
}

fn preedit_mark(
    cells: &[SmolStr],
    cursor: Option<(usize, usize)>,
    offset: usize,
) -> Option<PreeditMark> {
    let (start, end) = cursor?;
    let collapsed = start == end;
    let (start, end) = preedit_grapheme_range(
        cells,
        start.saturating_sub(offset),
        end.saturating_sub(offset),
    );
    Some(PreeditMark {
        start,
        end,
        collapsed,
    })
}

fn paint_preedit(
    overlay: &mut Overlay,
    cells: Vec<SmolStr>,
    mark: Option<PreeditMark>,
    x: f32,
    y: f32,
    right: f32,
    layout: &FrameLayout,
) -> f32 {
    let caret_w = (right - x).clamp(0.0, 1.0);
    let start = mark.as_ref().map_or(0, |mark| mark.start);
    let caret_x = (x + start as f32 * layout.cell_w).min(right - caret_w);
    let bottom = y + layout.cell_h;
    let underline = Srgb::new(180, 180, 220);
    if cells.is_empty() {
        if mark.is_some_and(|mark| mark.collapsed) && caret_w > 0.0 {
            paint_preedit_caret(overlay, caret_x, y, caret_w, layout.cell_h, underline);
        }
        return caret_x;
    }

    let width = cells.len() as f32 * layout.cell_w;
    let underline_h = (layout.cell_h * 0.08).max(1.5).min(layout.cell_h);
    overlay.rect((x, y, width, layout.cell_h), Srgb::new(40, 40, 55));
    overlay.rect((x, bottom - underline_h, width, underline_h), underline);

    if let Some(PreeditMark {
        start,
        end,
        collapsed,
    }) = mark
    {
        if end > start {
            let segment_h = (layout.cell_h * 0.14).max(2.5).min(layout.cell_h);
            overlay.rect(
                (
                    x + start as f32 * layout.cell_w,
                    bottom - segment_h,
                    (end - start) as f32 * layout.cell_w,
                    segment_h,
                ),
                underline,
            );
        } else if collapsed {
            paint_preedit_caret(overlay, caret_x, y, caret_w, layout.cell_h, underline);
        }
    }
    overlay.labels.push(Label {
        cells,
        x,
        y,
        color: Srgb::new(235, 235, 245),
        round_y_up: true,
        text_band: None,
    });
    caret_x
}

fn paint_preedit_caret(
    overlay: &mut Overlay,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    color: Srgb<u8>,
) {
    let inset = (height * 0.25).min(2.0);
    overlay.rect((x, y + inset, width, height - 2.0 * inset), color);
}

fn preedit_grapheme_range(
    cells: &[SmolStr],
    start: usize,
    end: usize,
) -> (usize, usize) {
    let (start, end) = (start.min(end), start.max(end));
    let grapheme_at = |byte, include_intersected| {
        let mut offset = 0;
        for (col, cell) in cells.iter().enumerate() {
            // Empty continuation cells belong to the preceding grapheme.
            if !cell.is_empty()
                && (offset >= byte || (include_intersected && byte < offset + cell.len()))
            {
                return col;
            }
            offset += cell.len();
        }
        cells.len()
    };
    (grapheme_at(start, start < end), grapheme_at(end, false))
}

#[cfg(test)]
fn test_fonts() -> FontSystem {
    FontSystem::embedded(16.0, 1)
}

#[cfg(test)]
mod tests {
    use terminal41::view::SearchAction;

    use super::preedit_grapheme_range;
    use super::*;

    #[test]
    fn find_keeps_the_live_bottom_match_in_the_grid() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        for setup in [b"".as_slice(), b"\x1b[?1049h", b"\x1b[72t"] {
            let mut term = terminal41::test_support::TestTerm::new(20, 4, 10, 16, 8);
            term.process(setup);
            term.process(b"\x1b[4;1Hneedle\x1b[?25l");
            term.update_search(SearchAction::Open);
            term.update_search(SearchAction::Append("needle"));
            let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let snap = snapshots.read();
            let layout = FrameLayout::for_snapshot(&fonts, 0, true, 91, snap);
            let band = search_bar_y(snap.total_rows, layout.cell_h, layout.tab_bar_h);
            let bottom = snap.rows.iter().find(|row| row.screen_row == 3).unwrap();
            assert_eq!(snap.viewport_rows, 4);
            assert!(bottom.active_match[..6].iter().all(|matched| *matched));
            assert_eq!(snap.cursor, None);
            assert!((band.end - 91.0).abs() < 1e-5);
            assert!(
                crate::layout::snapshot_row_y(3, snap, &layout) + layout.cell_h
                    <= band.start + 1e-5
            );
            assert_eq!(
                layout.terminal_image_clip(snap, 160.0, 91.0).bottom,
                band.start
            );
            assert_eq!(
                terminal_overlay(snap, &layout, 160.0, None, &mut fonts)
                    .ime_anchor
                    .unwrap()
                    .1,
                band.start
            );
        }
    }

    #[test]
    fn find_ime_uses_the_visible_grapheme_caret_without_a_terminal_cursor() {
        let fonts = font41::FontSystem::embedded(16.0, 1);
        let mut term = terminal41::test_support::TestTerm::new(11, 3, 10, 16, 8);
        term.process(b"\x1b[?25l");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("abcdefghijkl"));
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.cursor, None);
        let layout = FrameLayout::for_snapshot(&fonts, 12, true, 111, snap);
        let width = snap.viewport_cols as f32 * layout.cell_w + layout.gutter_px;
        let state = crate::PreeditState {
            text: "界e\u{301}".into(),
            cursor: Some(("界".len(), "界".len())),
            field: PreeditField::Find,
        };
        let overlay = terminal_overlay(snap, &layout, width, Some(&state), &mut test_fonts());
        assert_eq!(overlay.labels[0].cells.concat(), "Find: l");
        assert_eq!(overlay.labels[1].cells.concat(), "界e\u{301}");
        let caret = overlay.rects.last().unwrap().rect;
        let anchor = overlay.ime_anchor.unwrap();
        assert_eq!(caret.0, 9.0 * layout.cell_w);
        assert_eq!((anchor.0, anchor.1), (caret.0, overlay.labels[1].y));
        assert_eq!(overlay.labels[1].cells.len(), 3);

        let terminal_state = crate::PreeditState {
            field: PreeditField::Terminal,
            ..state
        };
        let idle = terminal_overlay(snap, &layout, width, None, &mut test_fonts());
        let wrong_field = terminal_overlay(
            snap,
            &layout,
            width,
            Some(&terminal_state),
            &mut test_fonts(),
        );
        assert_eq!(wrong_field.ime_anchor, idle.ime_anchor);
        assert_eq!(wrong_field.labels.len(), idle.labels.len());
    }

    #[test]
    fn find_keeps_the_selected_wide_grapheme_visible() {
        let mut fonts = test_fonts();
        let mut term = terminal41::test_support::TestTerm::new(21, 3, 10, 16, 8);
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("committed"));
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let state = crate::PreeditState {
            text: "\u{754c}".repeat(10) + "\u{8a9e}",
            cursor: Some((30, 33)),
            field: PreeditField::Find,
        };
        let layout = FrameLayout::for_snapshot(&fonts, 0, false, 64, snap);
        let overlay = terminal_overlay(
            snap,
            &layout,
            21.0 * layout.cell_w,
            Some(&state),
            &mut fonts,
        );
        assert!(overlay.labels[1].cells.concat().ends_with('\u{8a9e}'));
        let selection = overlay.rects.last().unwrap().rect;
        assert_eq!(selection.0, 18.0 * layout.cell_w);
        assert_eq!(selection.2, 2.0 * layout.cell_w);
        assert_eq!(overlay.ime_anchor.unwrap().0, selection.0);
    }

    #[test]
    fn find_fits_the_drawable_width_when_the_snapshot_is_wider() {
        let mut fonts = test_fonts();
        let mut term = terminal41::test_support::TestTerm::new(80, 3, 10, 16, 8);
        term.update_search(SearchAction::Open);
        let query = "a".repeat(60) + "suffix";
        term.update_search(SearchAction::Append(&query));
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let layout = FrameLayout::for_snapshot(&fonts, 12, false, 64, snap);
        let width = 40.5 * layout.cell_w;
        let state = crate::PreeditState {
            text: "\u{754c}".into(),
            cursor: Some((3, 3)),
            field: PreeditField::Find,
        };

        assert_eq!(snap.viewport_cols, 80);
        for preedit in [None, Some(&state)] {
            let overlay = terminal_overlay(snap, &layout, width, preedit, &mut fonts);
            let label = &overlay.labels[0];
            assert!(label.cells.concat().ends_with("suffix"));
            if preedit.is_some() {
                assert_eq!(overlay.labels[1].cells.concat(), state.text);
            }
            for label in &overlay.labels {
                assert!(label.x + label.cells.len() as f32 * layout.cell_w <= width);
            }
            let caret = overlay.rects.last().unwrap().rect;
            let anchor = overlay.ime_anchor.unwrap();
            assert_eq!(anchor.0, 39.0 * layout.cell_w);
            assert_eq!(caret.0, anchor.0);
            assert!(anchor.0 + anchor.2 <= width);
            assert!(caret.0 + caret.2 <= width);
        }
    }

    #[test]
    fn find_regex_mode_shows_prefix_invalid_status_and_narrow_widths() {
        let mut fonts = test_fonts();
        let mut term = terminal41::test_support::TestTerm::new(40, 3, 10, 16, 8);
        term.process(b"err 404\r\nerr 500");
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(r"err \d+"));
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let layout = FrameLayout::for_snapshot(&fonts, 0, false, 64, snap);
        let overlay = terminal_overlay(snap, &layout, 40.0 * layout.cell_w, None, &mut fonts);
        assert_eq!(overlay.labels.len(), 1);
        assert_eq!(overlay.labels[0].cells.concat(), r"Regex: err \d+  (1/2)");

        term.update_search(SearchAction::Append("["));
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let overlay = terminal_overlay(snap, &layout, 40.0 * layout.cell_w, None, &mut fonts);
        assert_eq!(overlay.labels.len(), 2);
        assert_eq!(overlay.labels[0].cells.concat(), r"Regex: err \d+[");
        assert_eq!(overlay.labels[1].cells.concat(), "  (invalid regex)");
        assert_eq!(overlay.labels[1].color, Srgb::new(240, 128, 128));

        for cols in [5usize, 8, 9, 20] {
            let width = cols as f32 * layout.cell_w;
            let narrow = terminal_overlay(snap, &layout, width, None, &mut fonts);
            for label in &narrow.labels {
                assert!(label.x + label.cells.len() as f32 * layout.cell_w <= width);
            }
            // When `(invalid regex)` cannot fit, the query bar itself uses the
            // error color so invalid patterns remain visible.
            assert_eq!(narrow.labels.len(), 1);
            assert_eq!(narrow.labels[0].color, Srgb::new(240, 128, 128));
            let caret = narrow.rects.last().unwrap().rect;
            assert!(caret.0 + caret.2 <= width);
            assert_eq!(narrow.rects.last().unwrap().color, Srgb::new(240, 128, 128));
        }

        // A zero-match regex in a narrow pane keeps the normal text color.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("missing"));
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let narrow_nomatch =
            terminal_overlay(snap, &layout, 20.0 * layout.cell_w, None, &mut fonts);
        assert_eq!(narrow_nomatch.labels[0].color, Srgb::new(220, 220, 220));

        // An incomplete regex search shows the warning status in wide panes
        // and falls back to the warning color in narrow panes.
        let mut incomplete_snap = snap.as_ref().clone();
        incomplete_snap.search = Some(terminal41::SearchSnapshot {
            query: ".*Z|".into(),
            mode: SearchMode::Regex,
            results: SearchResults::Incomplete,
        });
        let wide_incomplete = terminal_overlay(
            &incomplete_snap,
            &layout,
            40.0 * layout.cell_w,
            None,
            &mut fonts,
        );
        assert_eq!(wide_incomplete.labels.len(), 2);
        assert_eq!(
            wide_incomplete.labels[1].cells.concat(),
            "  (search incomplete)"
        );
        assert_eq!(wide_incomplete.labels[1].color, Srgb::new(240, 196, 108));
        let narrow_incomplete = terminal_overlay(
            &incomplete_snap,
            &layout,
            20.0 * layout.cell_w,
            None,
            &mut fonts,
        );
        assert_eq!(narrow_incomplete.labels.len(), 1);
        assert_eq!(narrow_incomplete.labels[0].color, Srgb::new(240, 196, 108));

        // Narrow panes still distinguish regex mode from literal mode: 3-7
        // columns show the compact `/` prefix, and 2 columns use the regex
        // accent color when not even `/` fits.
        let mut literal_snap = snap.as_ref().clone();
        literal_snap.search = Some(terminal41::SearchSnapshot {
            query: "a".into(),
            mode: SearchMode::Literal,
            results: SearchResults::NoMatch,
        });
        let mut regex_snap = snap.as_ref().clone();
        regex_snap.search = Some(terminal41::SearchSnapshot {
            query: "a".into(),
            mode: SearchMode::Regex,
            results: SearchResults::NoMatch,
        });
        for cols in [7usize, 3] {
            let width = cols as f32 * layout.cell_w;
            let lit = terminal_overlay(&literal_snap, &layout, width, None, &mut fonts);
            let reg = terminal_overlay(&regex_snap, &layout, width, None, &mut fonts);
            assert_eq!(lit.labels[0].cells.concat(), "a");
            assert_eq!(reg.labels[0].cells.concat(), "/");
            assert_eq!(reg.labels[0].color, Srgb::new(150, 210, 255));
            assert_eq!(reg.labels[1].cells.concat(), "a");
            assert_eq!(reg.labels[1].color, Srgb::new(220, 220, 220));
        }
        // In a 5-column pane, a literal `/a.b` query and a regex `/a.b` query
        // display the same visible characters (`/a.b`), so the compact `/`
        // prefix must use the regex accent color to keep the modes distinct.
        let mut slash_lit_snap = snap.as_ref().clone();
        slash_lit_snap.search = Some(terminal41::SearchSnapshot {
            query: "/a.b".into(),
            mode: SearchMode::Literal,
            results: SearchResults::NoMatch,
        });
        let mut slash_reg_snap = snap.as_ref().clone();
        slash_reg_snap.search = Some(terminal41::SearchSnapshot {
            query: "/a.b".into(),
            mode: SearchMode::Regex,
            results: SearchResults::NoMatch,
        });
        let five_cols = 5.0 * layout.cell_w;
        let slash_lit = terminal_overlay(&slash_lit_snap, &layout, five_cols, None, &mut fonts);
        let slash_reg = terminal_overlay(&slash_reg_snap, &layout, five_cols, None, &mut fonts);
        assert_eq!(slash_lit.labels.len(), 1);
        assert_eq!(slash_lit.labels[0].cells.concat(), "/a.b");
        assert_eq!(slash_lit.labels[0].color, Srgb::new(220, 220, 220));
        assert_eq!(slash_reg.labels.len(), 2);
        assert_eq!(slash_reg.labels[0].cells.concat(), "/");
        assert_eq!(slash_reg.labels[0].color, Srgb::new(150, 210, 255));
        assert_eq!(slash_reg.labels[1].cells.concat(), "a.b");
        assert_eq!(slash_reg.labels[1].color, Srgb::new(220, 220, 220));
        let tiny_width = 2.0 * layout.cell_w;
        let tiny_lit = terminal_overlay(&literal_snap, &layout, tiny_width, None, &mut fonts);
        let tiny_reg = terminal_overlay(&regex_snap, &layout, tiny_width, None, &mut fonts);
        assert_ne!(tiny_lit.labels[0].color, tiny_reg.labels[0].color);
        assert_ne!(
            tiny_lit.rects.last().unwrap().color,
            tiny_reg.rects.last().unwrap().color
        );
    }

    #[test]
    fn modal_queries_anchor_to_the_clipped_composition_on_the_painted_row() {
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        let size = (64.0, 300.0);
        let query = "long prefix界z";
        let palette = crate::CommandPaletteView {
            query: query.into(),
            labels: vec!["Action".into()],
            selected: 0,
            show_cursor: true,
        };
        let history = crate::HistoryDeletionView::new(query.into(), Default::default());
        for (kind, palette, history) in [
            (PreeditField::CommandPalette, Some(&palette), None),
            (PreeditField::HistoryFilter, None, Some(&history)),
        ] {
            let state = crate::PreeditState {
                text: "界e\u{301}".into(),
                cursor: Some((3, 3)),
                field: kind,
            };
            let draw = |state| {
                if let Some(view) = palette {
                    command_palette(view, &layout, &style, size, state, &mut test_fonts())
                } else {
                    history_deletion(history.unwrap(), &layout, size, state, &mut test_fonts())
                }
            };
            let painted = draw(Some(&state));
            let composition_index = if palette.is_some() { 1 } else { 2 };
            let label = &painted.labels[composition_index];
            let committed = &painted.labels[composition_index - 1];
            assert_eq!(label.cells.concat(), "界e\u{301}");
            assert_eq!(label.cells.len(), 3);
            assert!(query.ends_with(&committed.cells.concat()));
            assert_eq!(
                committed.x + committed.cells.len() as f32 * layout.cell_w,
                label.x
            );
            let (x, y, w, _) = painted.ime_anchor.unwrap();
            assert_eq!((x, y), (label.x + 2.0 * layout.cell_w, label.y));
            assert!(x + w <= size.0);
            assert!(
                painted
                    .rects
                    .iter()
                    .any(|span| span.rect == (x, y + 2.0, 1.0, 12.0))
            );
            let long = crate::PreeditState {
                text: "界".repeat(12),
                cursor: Some((36, 36)),
                field: kind,
            };
            let clipped = draw(Some(&long));
            let label = &clipped.labels[composition_index];
            assert!((1..12).contains(&label.cells.concat().chars().count()));
            let x = clipped.ime_anchor.unwrap().0;
            assert_eq!(x, label.x + label.cells.len() as f32 * layout.cell_w);

            let selection = crate::PreeditState {
                text: format!("{}\u{8a9e}", long.text),
                cursor: Some((36, 39)),
                field: kind,
            };
            let selected = draw(Some(&selection));
            let label = &selected.labels[composition_index];
            assert!(label.cells.concat().ends_with('\u{8a9e}'));
            let (x, selected_y, _, _) = selected.ime_anchor.unwrap();
            assert_eq!(x, label.x + (label.cells.len() - 2) as f32 * layout.cell_w);
            assert!(selected.rects.iter().any(|span| {
                span.rect
                    == (
                        x,
                        selected_y + layout.cell_h - 2.5,
                        2.0 * layout.cell_w,
                        2.5,
                    )
            }));

            let idle = draw(None);
            assert_eq!(idle.ime_anchor.unwrap().1, y);
            let wrong_field = crate::PreeditState {
                field: PreeditField::Find,
                ..state.clone()
            };
            let wrong = draw(Some(&wrong_field));
            assert_eq!(wrong.ime_anchor, idle.ime_anchor);
            assert_eq!(wrong.labels.len(), idle.labels.len());
        }
    }

    #[test]
    fn preedit_draws_a_caret_or_a_selection_only_when_ime_reports_one() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let text = "\u{754c}z";
        let draw = |text: &str, cursor| {
            preedit(
                snap,
                &crate::PreeditState {
                    text: text.into(),
                    cursor,
                    field: PreeditField::Terminal,
                },
                &layout,
                &mut test_fonts(),
            )
        };
        let after_wide = "\u{754c}".len();
        let before = draw(text, Some((0, 0)));
        let after = draw(text, Some((after_wide, after_wide)));
        let selected = draw(text, Some((0, after_wide)));
        assert_eq!(draw(text, None).rects.len(), 2);
        assert_eq!(before.rects[2].rect.0, 12.0);
        assert_eq!(after.rects[2].rect.0, 28.0);
        assert_eq!(after.rects[2].rect.2, 1.0);
        assert_eq!(selected.rects[2].rect.2, 16.0);
        let reversed = draw("abcd", Some((3, 1)));
        assert_eq!(reversed.rects[2].rect, (20.0, 37.5, 16.0, 2.5));
        let selected_accent = draw("e\u{301}x", Some((1, 3)));
        assert_eq!(selected_accent.rects[2].rect.0, 12.0);
        assert_eq!(selected_accent.rects[2].rect.2, 8.0);
    }

    #[test]
    fn terminal_ime_anchors_to_the_start_of_the_wide_glyph_under_the_caret() {
        let mut term = terminal41::test_support::TestTerm::new(8, 4, 0, 16, 8);
        term.process("A\u{ff2d}\x1b[1;3H".as_bytes());
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.input_caret, Some((0, 2)));

        let mut fonts = test_fonts();
        let mut layout = FrameLayout::for_snapshot(&fonts, 12, false, 64, snap);
        crate::layout::apply_terminal_layout_offsets(&mut layout, snap);
        let anchor = (
            12.0 + layout.cell_w,
            crate::layout::snapshot_row_y(0, snap, &layout),
            layout.cell_w,
            layout.cell_h,
        );
        assert_eq!(
            crate::layout::ime_cursor_rect(&fonts, 12, false, 64, (0, 2), snap),
            anchor
        );
        let right = terminal_right(snap, &layout);
        assert_eq!(
            terminal_overlay(snap, &layout, right, None, &mut fonts).ime_anchor,
            Some(anchor)
        );
        let state = crate::PreeditState {
            text: "x".into(),
            cursor: Some((0, 0)),
            field: PreeditField::Terminal,
        };
        let overlay = terminal_overlay(snap, &layout, right, Some(&state), &mut fonts);
        assert_eq!(overlay.labels[0].x, anchor.0);
        assert_eq!(overlay.ime_anchor, Some(anchor));
    }

    #[test]
    fn terminal_preedit_shifts_a_wide_grapheme_left_at_the_hidden_last_column_cursor() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[1;80H\x1b[?25l");
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.cursor, None);
        assert_eq!(snap.input_caret, Some((0, 79)));
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let right = terminal_right(snap, &layout);
        let text = "界\u{301}";
        let mut state = crate::PreeditState {
            text: text.into(),
            cursor: Some((text.len(), text.len())),
            field: PreeditField::Terminal,
        };
        let overlay = terminal_overlay(snap, &layout, right, Some(&state), &mut test_fonts());
        let label = &overlay.labels[0];
        assert_eq!(label.x, right - 16.0);
        assert_eq!(label.cells, [text, ""]);
        assert_eq!(overlay.rects[0].rect, (label.x, label.y, 16.0, 16.0));
        assert_eq!(overlay.ime_anchor, Some((right - 1.0, label.y, 1.0, 16.0)));
        assert_eq!(
            overlay.rects[2].rect,
            (right - 1.0, label.y + 2.0, 1.0, 12.0)
        );

        state.cursor = Some((0, text.len()));
        let overlay = terminal_overlay(snap, &layout, right, Some(&state), &mut test_fonts());
        assert_eq!(overlay.ime_anchor.unwrap().0, label.x);
        assert_eq!(overlay.rects[2].rect.0, label.x);
        assert_eq!(overlay.rects[2].rect.2, 16.0);
    }

    #[test]
    fn terminal_preedit_clips_to_the_surface_and_keeps_the_caret_in_view() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[1;80H");
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let text = "界界e\u{301}";
        let mut state = crate::PreeditState {
            text: text.into(),
            cursor: Some((text.len(), text.len())),
            field: PreeditField::Terminal,
        };
        let narrow = terminal_overlay(snap, &layout, 36.0, Some(&state), &mut test_fonts());
        assert_eq!(narrow.labels[0].cells, ["界", "", "e\u{301}"]);
        assert_eq!(narrow.labels[0].x, 12.0);
        assert_eq!(narrow.ime_anchor, Some((35.0, 0.0, 1.0, 16.0)));
        assert!(
            narrow
                .rects
                .iter()
                .all(|paint| paint.rect.0 + paint.rect.2 <= 36.0)
        );

        let single = terminal_overlay(snap, &layout, 20.0, Some(&state), &mut test_fonts());
        assert_eq!(single.labels[0].cells, ["e\u{301}"]);
        assert_eq!(single.ime_anchor, Some((19.0, 0.0, 1.0, 16.0)));

        state.text = "界".into();
        state.cursor = Some((0, 0));
        let too_narrow = terminal_overlay(snap, &layout, 20.0, Some(&state), &mut test_fonts());
        assert!(too_narrow.labels.is_empty());
        assert_eq!(too_narrow.rects[0].rect, (19.0, 2.0, 1.0, 12.0));
        assert_eq!(too_narrow.ime_anchor, Some((19.0, 0.0, 1.0, 16.0)));
        assert!(
            terminal_overlay(snap, &layout, 12.0, Some(&state), &mut test_fonts())
                .ime_anchor
                .is_none()
        );
    }

    #[test]
    fn terminal_preedit_keeps_the_selection_at_the_right_edge_in_view() {
        let mut term = terminal41::test_support::TestTerm::new(4, 4, 0, 16, 8);
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for (text, start, cells, x, width) in [
            ("abcde", 4, ["b", "c", "d", "e"], 24.0, 8.0),
            ("abcd\u{754c}", 4, ["c", "d", "\u{754c}", ""], 16.0, 16.0),
            ("abcdef", 1, ["b", "c", "d", "e"], 0.0, 32.0),
        ] {
            for cursor in [(start, text.len()), (text.len(), start)] {
                let state = crate::PreeditState {
                    text: text.into(),
                    cursor: Some(cursor),
                    field: PreeditField::Terminal,
                };
                let overlay = preedit(snapshots.read(), &state, &layout, &mut test_fonts());
                assert_eq!(overlay.labels[0].cells, cells);
                assert_eq!(overlay.ime_anchor, Some((x, 0.0, 8.0, 16.0)));
                assert_eq!(overlay.rects[2].rect, (x, 13.5, width, 2.5));
            }
        }
    }

    #[test]
    fn toast_keeps_its_label_below_the_tab_bar_on_a_one_row_surface() {
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        let message = crate::Toast {
            text: "Saved".into(),
        };
        let overlay = toast(&message, &layout, &style, (100.0, 40.0), &mut test_fonts());
        assert_eq!(overlay.labels[0].cells, ["S", "a", "v", "e", "d"]);
        assert_eq!(overlay.labels[0].y, 24.0);
    }

    #[test]
    fn cards_fit_wide_paths_and_hints_in_a_narrow_surface() {
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        let path = format!("/{}.rec", "\u{754c}\u{1f600}".repeat(30));
        let size = (100.0, 300.0);
        let overlays = [
            toast(
                &crate::Toast { text: path.clone() },
                &layout,
                &style,
                size,
                &mut test_fonts(),
            ),
            recording_popup(
                &crate::RecordingPopup::new(vec![path.clone()]),
                &layout,
                size,
                &mut test_fonts(),
            ),
        ];
        for (index, overlay) in overlays.into_iter().enumerate() {
            let label = &overlay.labels[0];
            assert!(
                label.cells.iter().any(|cell| cell.is_empty()),
                "wide cell continuation"
            );
            assert!(
                label.cells.iter().any(|cell| cell == "\u{2026}") == (index == 0),
                "only the toast truncates the path"
            );
            for label in overlay.labels {
                let right = label.x + label.cells.len() as f32 * layout.cell_w;
                assert!(label.x >= 0.0 && right <= size.0, "label outside surface");
            }
        }
    }

    #[test]
    fn overlays_reserve_the_actual_ellipsis_width_and_keep_the_caret_aligned() {
        let mut fonts = FontSystem::embedded(18.0, 1);
        for (cell_width, suffix_width) in [(10, 1), (5, 2)] {
            fonts
                .set_cell_dimensions(cell_width, fonts.cell_height())
                .unwrap();
            let layout = FrameLayout::new(&fonts, 0, false, 320);
            let style = CardStyle::consent(layout.cell_h);
            let size = (12.0 * layout.cell_w, 320.0);
            let toast = toast(
                &crate::Toast {
                    text: "x".repeat(40),
                },
                &layout,
                &style,
                size,
                &mut fonts,
            );
            let label = &toast.labels[0];
            let suffix = &label.cells[label.cells.len() - suffix_width..];
            assert_eq!(suffix[0], "\u{2026}");
            assert!(suffix[1..].iter().all(SmolStr::is_empty));
            assert!(label.x + label.cells.len() as f32 * layout.cell_w <= size.0);

            let view = crate::CommandPaletteView {
                query: "x\u{2026}".into(),
                labels: vec!["\u{2026}y".into()],
                show_cursor: true,
                selected: 0,
            };
            let panel = command_palette(&view, &layout, &style, size, None, &mut fonts);
            assert_eq!(panel.labels[1].cells[suffix_width], "y");
            let caret = panel.labels[0].x + (1 + suffix_width) as f32 * layout.cell_w;
            assert_eq!(panel.ime_anchor.unwrap().0, caret);
        }
    }

    #[test]
    fn preedit_range_uses_visible_grapheme_positions() {
        let mut fonts = test_fonts();
        let mut range = |text, start, end, limit| {
            preedit_grapheme_range(&cells(&mut fonts, text, limit), start, end)
        };
        assert_eq!(range("hello", 1, 4, 5), (1, 4));
        assert_eq!(range("hi", 0, 2, 2), (0, 2));
        assert_eq!(range("abcde", 0, 5, 3), (0, 3));
        assert_eq!(range("あいう", 3, 6, 4), (2, 4));
        assert_eq!(range("e\u{301}x", 0, 1, 2), (0, 1));
        assert_eq!(range("e\u{301}x", 1, 1, 2), (1, 1));
        assert_eq!(range("e\u{301}x", 3, 4, 2), (1, 2));
    }
}

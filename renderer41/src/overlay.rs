mod command_completion;
mod command_palette;
mod history_confirmation;
mod history_deletion;
mod image_tooltip;
mod permission_modal;
mod recording_popup;
mod toast;

pub use command_completion::CompletionPaint;
pub use command_completion::command_completion;
pub use command_palette::command_palette;
pub use command_palette::command_palette_can_accept;
pub use command_palette::command_palette_row_at;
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
use terminal41::TermSnapshot;
pub use toast::toast;
use unicode_segmentation::UnicodeSegmentation;

use crate::card::CardPaint;
use crate::card::CardStyle;
use crate::card::card_item_paint;
use crate::card::card_paint;
use crate::layout::FrameLayout;

#[derive(Default)]
pub struct Overlay {
    pub rects: Vec<CardPaint>,
    pub labels: Vec<Label>,
    pub text_band: Option<(f32, f32)>,
}

pub struct Label {
    pub cells: Vec<SmolStr>,
    pub x: f32,
    pub y: f32,
    pub color: Srgb<u8>,
    pub round_y_up: bool,
}

impl Label {
    fn new(
        text: &str,
        x: f32,
        y: f32,
        color: Srgb<u8>,
    ) -> Self {
        Self {
            cells: crate::text::chrome_cells(text, usize::MAX),
            x,
            y,
            color,
            round_y_up: false,
        }
    }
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
        text: &str,
        x: f32,
        y: f32,
        color: Srgb<u8>,
    ) {
        self.labels.push(Label::new(text, x, y, color));
    }

    fn centered_label(
        &mut self,
        text: &str,
        panel: (f32, f32, f32, f32),
        y: f32,
        layout: &FrameLayout,
        color: Srgb<u8>,
    ) {
        let text_width: usize = text
            .graphemes(true)
            .map(crate::text::chrome_grapheme_width)
            .sum();
        let text_width = text_width as f32 * layout.cell_w;
        let x = panel.0 + (panel.2 - text_width) * 0.5;
        self.label(text, x, y, color);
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

struct FindField<'a> {
    prefix: &'a str,
    query: &'a str,
    preedit: &'a str,
    preedit_offset: usize,
    preedit_col: usize,
    caret_col: usize,
    cols: usize,
}

fn text_columns(text: &str) -> usize {
    text.graphemes(true)
        .map(crate::text::chrome_grapheme_width)
        .sum()
}

fn trailing_columns(
    text: &str,
    available: usize,
) -> (&str, usize) {
    let mut width = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let columns = crate::text::chrome_grapheme_width(grapheme);
        if width + columns > available {
            break;
        }
        width += columns;
        start = index;
    }
    (&text[start..], width)
}

impl<'a> FindField<'a> {
    fn new(
        snap: &'a TermSnapshot,
        preedit: Option<&'a crate::PreeditState>,
    ) -> Option<Self> {
        let search = snap.search.as_ref()?;
        let cols = snap.viewport_cols as usize;
        let available = cols.checked_sub(1)?;
        let composition = preedit.map_or("", |state| state.text.as_str());
        let cursor = preedit
            .and_then(|state| state.cursor)
            .map(|(start, _)| start);
        let trailing_width = if composition.is_empty() {
            search
                .query
                .graphemes(true)
                .next_back()
                .map(crate::text::chrome_grapheme_width)
        } else {
            Some(text_columns(composition).min(available))
        };
        let prefix = match trailing_width {
            Some(width) if cols <= 6 + width => "",
            Some(_) => "Find: ",
            None => &"Find: "[..6.min(available)],
        };
        let available = available - prefix.len();
        let cursor_index = cursor.map_or(composition.len(), |byte| {
            composition
                .grapheme_indices(true)
                .map(|(index, _)| index)
                .find(|index| *index >= byte)
                .unwrap_or(composition.len())
        });
        let (before_cursor, before_cursor_width) =
            trailing_columns(&composition[..cursor_index], available);
        let preedit_offset = cursor_index - before_cursor.len();
        let composition = &composition[preedit_offset..];
        let mut composition_width = 0;
        for grapheme in composition.graphemes(true) {
            let width = crate::text::chrome_grapheme_width(grapheme);
            if composition_width + width > available {
                break;
            }
            composition_width += width;
        }
        let (query, query_width) = trailing_columns(&search.query, available - composition_width);
        let preedit_col = prefix.len() + query_width;
        let caret_col = preedit_col + before_cursor_width.min(composition_width);
        Some(Self {
            prefix,
            query,
            preedit: composition,
            preedit_offset,
            preedit_col,
            caret_col,
            cols,
        })
    }

    fn caret_rect(
        &self,
        snap: &TermSnapshot,
        layout: &FrameLayout,
    ) -> (f32, f32, f32, f32) {
        (
            self.caret_col as f32 * layout.cell_w,
            search_bar_y(snap.total_rows, layout.cell_h, layout.tab_bar_h).start,
            layout.cell_w,
            layout.cell_h,
        )
    }
}

pub fn ime_anchor(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    preedit: Option<&crate::PreeditState>,
) -> Option<(f32, f32, f32, f32)> {
    if snap.search_active {
        let field = FindField::new(snap, preedit.filter(|state| state.in_find))?;
        Some(field.caret_rect(snap, layout))
    } else {
        snap.cursor
            .map(|cursor| crate::layout::cursor_cell_rect(snap, cursor, layout))
    }
}

pub fn terminal_overlay(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    width: f32,
    preedit_state: Option<&crate::PreeditState>,
) -> Overlay {
    if snap.search_active {
        search_bar(
            snap,
            layout,
            width,
            preedit_state.filter(|state| state.in_find),
        )
    } else {
        preedit_state
            .filter(|state| !state.in_find)
            .map_or_else(Overlay::default, |state| preedit(snap, state, layout))
    }
}

pub fn search_bar(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    width: f32,
    preedit: Option<&crate::PreeditState>,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(field) = FindField::new(snap, preedit) else {
        return overlay;
    };
    let search = snap.search.as_ref().unwrap();
    let counter = match search.match_count {
        _ if search.pending => "  (searching...)".to_owned(),
        0 if search.query.is_empty() => String::new(),
        0 => "  (no match)".to_owned(),
        count => format!("  ({}/{count})", search.active_idx + 1),
    };
    let (caret_x, y, _, _) = field.caret_rect(snap, layout);
    overlay.text_band = Some((y, y + layout.cell_h));
    let color = Srgb::new(220, 220, 220);
    overlay.rect((0.0, y, width, layout.cell_h), Srgb::new(24, 24, 32));
    let composition_cells =
        crate::text::chrome_cells(field.preedit, field.cols - field.preedit_col - 1);
    let counter_col = field.preedit_col + composition_cells.len();
    let show_counter = field.query == search.query && counter_col + counter.len() <= field.cols;
    let mut text = format!("{}{}", field.prefix, field.query);
    if show_counter && composition_cells.is_empty() {
        text.push_str(&counter);
    }
    overlay.label(&text, 0.0, y, color);
    if show_counter && !composition_cells.is_empty() && !counter.is_empty() {
        overlay.label(&counter, counter_col as f32 * layout.cell_w, y, color);
    }
    if !composition_cells.is_empty() {
        let x = field.preedit_col as f32 * layout.cell_w;
        let cursor = preedit.and_then(|state| state.cursor).map(|(start, end)| {
            (
                start.saturating_sub(field.preedit_offset),
                end.saturating_sub(field.preedit_offset),
            )
        });
        paint_preedit(
            &mut overlay,
            composition_cells,
            field.preedit,
            cursor,
            x,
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
            color,
        );
    }
    overlay
}

pub fn preedit(
    snap: &TermSnapshot,
    preedit: &crate::PreeditState,
    layout: &FrameLayout,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some((row, col)) = snap.cursor else {
        return overlay;
    };
    let (x, y, cell_width, _) = crate::layout::cursor_cell_rect(snap, (row, col), layout);
    let physical_col = col.saturating_mul((cell_width / layout.cell_w) as u32);
    let cells = crate::text::chrome_cells(
        &preedit.text,
        snap.viewport_cols.saturating_sub(physical_col) as usize,
    );
    let right = layout.gutter_px + snap.viewport_cols as f32 * layout.cell_w;
    paint_preedit(
        &mut overlay,
        cells,
        &preedit.text,
        preedit.cursor,
        x,
        y,
        right,
        layout,
    );
    overlay
}

#[allow(clippy::too_many_arguments)]
fn paint_preedit(
    overlay: &mut Overlay,
    cells: Vec<SmolStr>,
    text: &str,
    cursor: Option<(usize, usize)>,
    x: f32,
    y: f32,
    right: f32,
    layout: &FrameLayout,
) {
    if cells.is_empty() {
        return;
    }

    let width = cells.len() as f32 * layout.cell_w;
    let bottom = y + layout.cell_h;
    let underline = Srgb::new(180, 180, 220);
    let underline_h = (layout.cell_h * 0.08).max(1.5).min(layout.cell_h);
    overlay.rect((x, y, width, layout.cell_h), Srgb::new(40, 40, 55));
    overlay.rect((x, bottom - underline_h, width, underline_h), underline);

    if let Some((start, end)) = cursor {
        let collapsed = start == end;
        let (start, end) = preedit_grapheme_range(text, start, end, cells.len());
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
            let caret_x = (x + start as f32 * layout.cell_w).min(right - 1.0);
            let inset = (layout.cell_h * 0.25).min(2.0);
            overlay.rect(
                (caret_x, y + inset, 1.0, layout.cell_h - 2.0 * inset),
                underline,
            );
        }
    }
    overlay.labels.push(Label {
        cells,
        x,
        y,
        color: Srgb::new(235, 235, 245),
        round_y_up: true,
    });
}

fn preedit_grapheme_range(
    text: &str,
    start: usize,
    end: usize,
    visible: usize,
) -> (usize, usize) {
    let grapheme_at = |byte| {
        let width: usize = text
            .grapheme_indices(true)
            .take_while(|(index, _)| *index < byte)
            .map(|(_, grapheme)| crate::text::chrome_grapheme_width(grapheme))
            .sum();
        width.min(visible)
    };
    let start = grapheme_at(start);
    (start, grapheme_at(end).max(start))
}

#[cfg(test)]
mod tests {
    use super::preedit_grapheme_range;
    use super::*;

    #[test]
    fn find_keeps_the_live_bottom_match_in_the_grid() {
        use terminal41::view::SearchAction;

        let mut fonts = font41::FontSystem::new(None, 16.0, 1);
        fonts.cell_width = 8;
        fonts.cell_height = 16;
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
            assert_eq!(ime_anchor(snap, &layout, None).unwrap().1, band.start);
        }
    }

    #[test]
    fn find_ime_uses_the_visible_grapheme_caret_without_a_terminal_cursor() {
        use terminal41::view::SearchAction;

        let fonts = font41::FontSystem::new(None, 16.0, 1);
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
            in_find: true,
        };
        let overlay = terminal_overlay(snap, &layout, width, Some(&state));
        assert_eq!(overlay.labels[0].cells.concat(), "Find: l");
        assert_eq!(overlay.labels[1].cells.concat(), "界e\u{301}");
        let caret = overlay.rects.last().unwrap().rect;
        let anchor = ime_anchor(snap, &layout, Some(&state)).unwrap();
        assert_eq!(caret.0, 9.0 * layout.cell_w);
        assert_eq!((anchor.0, anchor.1), (caret.0, overlay.labels[1].y));
        assert_eq!(overlay.labels[1].cells.len(), 3);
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
        };
        let text = "\u{754c}z";
        let draw = |cursor| {
            preedit(
                snap,
                &crate::PreeditState {
                    text: text.into(),
                    cursor,
                    in_find: false,
                },
                &layout,
            )
        };
        let after_wide = "\u{754c}".len();
        let before = draw(Some((0, 0)));
        let after = draw(Some((after_wide, after_wide)));
        let selected = draw(Some((0, after_wide)));
        assert_eq!(draw(None).rects.len(), 2);
        assert_eq!(before.rects[2].rect.0, 12.0);
        assert_eq!(after.rects[2].rect.0, 28.0);
        assert_eq!(after.rects[2].rect.2, 1.0);
        assert_eq!(selected.rects[2].rect.2, 16.0);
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
        };
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        let path = format!("/{}.rec", "\u{754c}\u{1f600}".repeat(30));
        let size = (100.0, 300.0);
        let overlays = [
            toast(&crate::Toast { text: path.clone() }, &layout, &style, size),
            recording_popup(
                &crate::RecordingPopup::new(vec![path.clone()]),
                &layout,
                &style,
                size,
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
    fn preedit_range_uses_visible_grapheme_positions() {
        assert_eq!(preedit_grapheme_range("hello", 1, 4, 5), (1, 4));
        assert_eq!(preedit_grapheme_range("hi", 0, 2, 2), (0, 2));
        assert_eq!(preedit_grapheme_range("abcde", 0, 5, 3), (0, 3));
        assert_eq!(preedit_grapheme_range("あいう", 3, 6, 4), (2, 4));
        assert_eq!(preedit_grapheme_range("e\u{301}x", 3, 4, 2), (1, 2));
    }
}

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
pub use command_completion::command_editor_for_completion;
pub use command_palette::command_palette;
pub use command_palette::command_palette_can_accept;
pub use command_palette::command_palette_row_at;
pub use history_confirmation::history_confirmation_fits;
pub use history_confirmation::history_confirmation_modal;
pub(crate) use history_deletion::HistoryReviewText;
pub use history_deletion::history_deletion;
pub use history_deletion::history_deletion_visible_rows;
pub use image_tooltip::image_tooltip;
pub use image_tooltip::image_tooltip_pointer;
use palette::Srgb;
pub use permission_modal::permission_modal;
pub use recording_popup::recording_popup;
pub(crate) use recording_popup::recording_popup_fits;
use smol_str::SmolStr;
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

#[derive(Default)]
pub struct Overlay {
    pub rects: Vec<CardPaint>,
    pub labels: Vec<Label>,
    pub text_band: Option<(f32, f32)>,
    pub ime_anchor: Option<ImeAnchor>,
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

struct QueryText<'a> {
    query: &'a str,
    query_width: usize,
    composition: &'a str,
    composition_width: usize,
    cursor: Option<(usize, usize)>,
    caret_col: usize,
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

impl<'a> QueryText<'a> {
    fn new(
        query: &'a str,
        state: Option<&'a crate::PreeditState>,
        available: usize,
    ) -> Self {
        let composition = state.map_or("", |state| state.text.as_str());
        let cursor = state.and_then(|state| state.cursor);
        let cursor_index = cursor.map_or(composition.len(), |(byte, _)| {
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
        let (query, query_width) = trailing_columns(query, available - composition_width);
        Self {
            query,
            query_width,
            composition,
            composition_width,
            cursor: cursor.map(|(start, end)| {
                (
                    start.saturating_sub(preedit_offset),
                    end.saturating_sub(preedit_offset),
                )
            }),
            caret_col: query_width + before_cursor_width.min(composition_width),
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
    ) {
        let field = QueryText::new(query, state, self.cols);
        let caret_x = (self.x + field.caret_col as f32 * layout.cell_w).min(self.right - 1.0);
        overlay.ime_anchor = Some((
            caret_x,
            self.y,
            layout.cell_w.min(self.right - caret_x),
            layout.cell_h,
        ));
        overlay.label(field.query, self.x, self.y, color);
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
        &self,
        overlay: &mut Overlay,
        x: f32,
        y: f32,
        right: f32,
        layout: &FrameLayout,
    ) {
        if self.composition_width == 0 {
            return;
        }
        paint_preedit(
            overlay,
            crate::text::chrome_cells(self.composition, self.composition_width),
            preedit_mark(self.composition, self.cursor, 0, self.composition_width),
            x + self.query_width as f32 * layout.cell_w,
            y,
            right,
            layout,
        );
    }
}

fn find_query<'a>(
    query: &'a str,
    preedit: Option<&'a crate::PreeditState>,
    cols: usize,
) -> Option<(&'static str, QueryText<'a>)> {
    let available = cols.checked_sub(1)?;
    let composition = preedit.map_or("", |state| state.text.as_str());
    let trailing_width = if composition.is_empty() {
        query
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
    Some((
        prefix,
        QueryText::new(query, preedit, available - prefix.len()),
    ))
}

pub fn ime_anchor(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    preedit: Option<&crate::PreeditState>,
) -> Option<ImeAnchor> {
    terminal_overlay(snap, layout, terminal_right(snap, layout), preedit).ime_anchor
}

pub fn dialog_query_overlay(
    layout: &FrameLayout,
    style: &CardStyle,
    size: (f32, f32),
    blocks_query: bool,
    palette: Option<&crate::CommandPaletteView>,
    history: Option<&crate::HistoryDeletionView>,
    preedit: Option<&crate::PreeditState>,
) -> Option<Overlay> {
    if blocks_query {
        Some(Overlay::default())
    } else if let Some(view) = palette {
        Some(command_palette(view, layout, style, size, preedit))
    } else {
        history.map(|view| history_deletion(view, layout, style, size, preedit))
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
            preedit_state.filter(|state| state.field == PreeditField::Find),
        )
    } else if let Some(state) = preedit_state.filter(|state| state.field == PreeditField::Terminal)
    {
        terminal_preedit(snap, state, layout, width)
    } else {
        Overlay {
            ime_anchor: snap
                .input_caret
                .map(|caret| crate::layout::cursor_cell_rect(snap, caret, layout)),
            ..Overlay::default()
        }
    }
}

pub fn search_bar(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    width: f32,
    preedit: Option<&crate::PreeditState>,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(search) = snap.search.as_ref() else {
        return overlay;
    };
    let Some((prefix, field)) = find_query(&search.query, preedit, snap.viewport_cols as usize)
    else {
        return overlay;
    };
    let counter = match search.match_count {
        _ if search.pending => "  (searching...)".to_owned(),
        0 if search.query.is_empty() => String::new(),
        0 => "  (no match)".to_owned(),
        count => format!("  ({}/{count})", search.active_idx + 1),
    };
    let caret_x = (prefix.len() + field.caret_col) as f32 * layout.cell_w;
    let y = search_bar_y(snap.total_rows, layout.cell_h, layout.tab_bar_h).start;
    overlay.ime_anchor = Some((caret_x, y, layout.cell_w, layout.cell_h));
    overlay.text_band = Some((y, y + layout.cell_h));
    let color = Srgb::new(220, 220, 220);
    overlay.rect((0.0, y, width, layout.cell_h), Srgb::new(24, 24, 32));
    let counter_col = prefix.len() + field.query_width + field.composition_width;
    let show_counter =
        field.query == search.query && counter_col + counter.len() <= snap.viewport_cols as usize;
    let mut text = format!("{prefix}{}", field.query);
    if show_counter && field.composition_width == 0 {
        text.push_str(&counter);
    }
    overlay.label(&text, 0.0, y, color);
    if show_counter && field.composition_width != 0 && !counter.is_empty() {
        overlay.label(&counter, counter_col as f32 * layout.cell_w, y, color);
    }
    if field.composition_width != 0 {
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
    terminal_preedit(snap, preedit, layout, terminal_right(snap, layout))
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
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(caret) = snap.input_caret else {
        return overlay;
    };
    let (cursor_x, y, cursor_width, h) = crate::layout::cursor_cell_rect(snap, caret, layout);
    let right = width.min(terminal_right(snap, layout));
    if right <= layout.gutter_px || layout.cell_w <= 0.0 {
        return overlay;
    }
    let cols = ((right - layout.gutter_px) / layout.cell_w).floor() as usize;
    let (offset, cells) = crate::text::preedit_window(preedit, cols);
    let full_cell_right = layout.gutter_px + cols as f32 * layout.cell_w;
    let last_start = if cells.is_empty() {
        (right - 1.0).max(layout.gutter_px)
    } else {
        full_cell_right - cells.len() as f32 * layout.cell_w
    };
    let x = cursor_x.min(last_start);
    let mark = preedit_mark(&preedit.text[offset..], preedit.cursor, offset, cells.len());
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
    text: &str,
    cursor: Option<(usize, usize)>,
    offset: usize,
    visible: usize,
) -> Option<PreeditMark> {
    let (start, end) = cursor?;
    let collapsed = start == end;
    let (start, end) = preedit_grapheme_range(
        text,
        start.saturating_sub(offset),
        end.saturating_sub(offset),
        visible,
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
            assert_eq!(
                terminal_overlay(snap, &layout, 160.0, None)
                    .ime_anchor
                    .unwrap()
                    .1,
                band.start
            );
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
            field: PreeditField::Find,
        };
        let overlay = terminal_overlay(snap, &layout, width, Some(&state));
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
        let idle = terminal_overlay(snap, &layout, width, None);
        let wrong_field = terminal_overlay(snap, &layout, width, Some(&terminal_state));
        assert_eq!(wrong_field.ime_anchor, idle.ime_anchor);
        assert_eq!(wrong_field.labels.len(), idle.labels.len());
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
            let draw = |blocked, state| {
                dialog_query_overlay(&layout, &style, size, blocked, palette, history, state)
                    .unwrap()
            };
            let painted = draw(false, Some(&state));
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
            let clipped = draw(false, Some(&long));
            let label = &clipped.labels[composition_index];
            assert!((1..12).contains(&label.cells.concat().chars().count()));
            let x = clipped.ime_anchor.unwrap().0;
            assert_eq!(x, label.x + label.cells.len() as f32 * layout.cell_w);
            let blocked = draw(true, Some(&state));
            assert!(blocked.ime_anchor.is_none());
            assert!(blocked.labels.is_empty());
            let idle = draw(false, None);
            assert_eq!(idle.ime_anchor.unwrap().1, y);
            let wrong_field = crate::PreeditState {
                field: PreeditField::Find,
                ..state.clone()
            };
            let wrong = draw(false, Some(&wrong_field));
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
        let draw = |cursor| {
            preedit(
                snap,
                &crate::PreeditState {
                    text: text.into(),
                    cursor,
                    field: PreeditField::Terminal,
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
        let overlay = terminal_overlay(snap, &layout, right, Some(&state));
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
        let overlay = terminal_overlay(snap, &layout, right, Some(&state));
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
        let narrow = terminal_overlay(snap, &layout, 36.0, Some(&state));
        assert_eq!(narrow.labels[0].cells, ["界", "", "e\u{301}"]);
        assert_eq!(narrow.labels[0].x, 12.0);
        assert_eq!(narrow.ime_anchor, Some((35.0, 0.0, 1.0, 16.0)));
        assert!(
            narrow
                .rects
                .iter()
                .all(|paint| paint.rect.0 + paint.rect.2 <= 36.0)
        );

        let single = terminal_overlay(snap, &layout, 20.0, Some(&state));
        assert_eq!(single.labels[0].cells, ["e\u{301}"]);
        assert_eq!(single.ime_anchor, Some((19.0, 0.0, 1.0, 16.0)));

        state.text = "界".into();
        state.cursor = Some((0, 0));
        let too_narrow = terminal_overlay(snap, &layout, 20.0, Some(&state));
        assert!(too_narrow.labels.is_empty());
        assert_eq!(too_narrow.rects[0].rect, (19.0, 2.0, 1.0, 12.0));
        assert_eq!(too_narrow.ime_anchor, Some((19.0, 0.0, 1.0, 16.0)));
        assert!(
            terminal_overlay(snap, &layout, 12.0, Some(&state))
                .ime_anchor
                .is_none()
        );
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

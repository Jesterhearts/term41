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
pub use history_confirmation::history_confirmation_modal;
pub use history_deletion::history_deletion;
pub use history_deletion::history_deletion_visible_rows;
pub use image_tooltip::image_tooltip;
use palette::Srgb;
pub use permission_modal::permission_modal;
pub use recording_popup::recording_popup;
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

/// Vertical bounds of the Find bar in window pixels.
pub fn search_bar_y(
    viewport_rows: u32,
    cell_height: f32,
    tab_bar_height: f32,
) -> std::ops::Range<f32> {
    let top = viewport_rows.saturating_sub(1) as f32 * cell_height + tab_bar_height;
    top..top + cell_height
}

pub fn search_bar(
    snap: &TermSnapshot,
    layout: &FrameLayout,
    width: f32,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(search) = &snap.search else {
        return overlay;
    };
    let cols = snap.viewport_cols;
    let rows = snap.viewport_rows;
    if rows == 0 || cols == 0 {
        return overlay;
    }

    let counter = match search.match_count {
        _ if search.pending => "  (searching...)".to_owned(),
        0 if search.query.is_empty() => String::new(),
        0 => "  (no match)".to_owned(),
        count => format!("  ({}/{count})", search.active_idx + 1),
    };
    let trailing_width = search
        .query
        .graphemes(true)
        .next_back()
        .map(crate::text::chrome_grapheme_width);
    let prefix = match trailing_width {
        Some(width) if cols as usize <= 6 + width => "",
        Some(_) => "Find: ",
        None => &"Find: "[..6.min(cols as usize - 1)],
    };
    let mut query_width = 0;
    let mut query_start = search.query.len();
    let available = cols as usize - prefix.len() - 1;
    for (start, grapheme) in search.query.grapheme_indices(true).rev() {
        let width = crate::text::chrome_grapheme_width(grapheme);
        if query_width + width > available {
            break;
        }
        query_start = start;
        query_width += width;
    }
    let caret_col = prefix.len() + query_width;
    let counter = if query_start == 0 && caret_col + counter.len() <= cols as usize {
        counter.as_str()
    } else {
        ""
    };
    let text = format!("{prefix}{}{counter}", &search.query[query_start..]);
    let cells = crate::text::chrome_cells(&text, cols as usize);
    let y = search_bar_y(rows, layout.cell_h, layout.tab_bar_h).start;
    let color = Srgb::new(220, 220, 220);
    overlay.rect((0.0, y, width, layout.cell_h), Srgb::new(24, 24, 32));
    overlay.rect(
        (
            caret_col as f32 * layout.cell_w,
            y + layout.cell_h * 0.1,
            (layout.cell_w * 0.1).max(1.0),
            layout.cell_h * 0.8,
        ),
        color,
    );
    overlay.labels.push(Label {
        cells,
        x: 0.0,
        y,
        color,
        round_y_up: false,
    });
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
    if cells.is_empty() {
        return overlay;
    }

    let width = cells.len() as f32 * layout.cell_w;
    let bottom = y + layout.cell_h;
    let underline = Srgb::new(180, 180, 220);
    let underline_h = (layout.cell_h * 0.08).max(1.5);
    overlay.rect((x, y, width, layout.cell_h), Srgb::new(40, 40, 55));
    overlay.rect((x, bottom - underline_h, width, underline_h), underline);

    if let Some((start, end)) = preedit.cursor {
        let collapsed = start == end;
        let (start, end) = preedit_grapheme_range(&preedit.text, start, end, cells.len());
        if end > start {
            let segment_h = (layout.cell_h * 0.14).max(2.5);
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
            let right = layout.gutter_px + snap.viewport_cols as f32 * layout.cell_w;
            let caret_x = (x + start as f32 * layout.cell_w).min(right - 1.0);
            overlay.rect(
                (caret_x, y + 2.0, 1.0, (layout.cell_h - 4.0).max(1.0)),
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
    overlay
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
        let size = (100.0, 180.0);
        let overlays = [
            toast(&crate::Toast { text: path.clone() }, &layout, &style, size),
            recording_popup(
                &crate::RecordingPopup {
                    lines: vec![path.clone()],
                },
                &layout,
                &style,
                size,
            ),
            history_confirmation_modal(
                &crate::HistoryConfirmationModal {
                    title: path.clone(),
                    message: path,
                },
                &layout,
                &style,
                size,
            ),
        ];
        for overlay in overlays {
            let label = &overlay.labels[0];
            assert!(
                label.cells.iter().any(|cell| cell.is_empty()),
                "wide cell continuation"
            );
            assert!(
                label.cells.iter().any(|cell| cell == "\u{2026}"),
                "visible truncation marker"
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

use std::sync::Arc;

use smol_str::SmolStr;
use unicode_segmentation::UnicodeSegmentation;

use super::Label;
use super::Overlay;
use super::QueryLine;
use crate::PreeditField;
use crate::PreeditState;
use crate::card::CardStyle;
use crate::card::ConsentGeometry;
use crate::layout::FrameLayout;

pub enum HistoryDeletionPan {
    Columns(isize),
    Page { forward: bool },
    Edge { forward: bool },
}

pub struct HistoryDeletionRow {
    command: HistoryReviewText,
    cwd: HistoryReviewText,
}

impl HistoryDeletionRow {
    pub fn new(
        command: &str,
        directory_label: &str,
    ) -> Self {
        Self {
            command: HistoryReviewText::new(command, true),
            cwd: HistoryReviewText::new(directory_label, false),
        }
    }
}

/// History deletion results in display order, shared between redraws.
#[derive(Clone)]
pub struct HistoryDeletionView {
    ready: bool,
    query: String,
    rows: Arc<[Arc<HistoryDeletionRow>]>,
    // Scrolling changes the visible slice of the same reviewed results.
    pub scroll: usize,
    text_scroll: usize,
    max_columns: (usize, usize),
    presented: crate::consent::ConsentPresentation,
}

impl HistoryDeletionView {
    pub fn new(
        query: String,
        rows: Arc<[Arc<HistoryDeletionRow>]>,
    ) -> Self {
        let max_columns = rows.iter().fold((0, 0), |(command, cwd), row| {
            (command.max(row.command.width()), cwd.max(row.cwd.width()))
        });
        Self {
            ready: true,
            query,
            rows,
            scroll: 0,
            text_scroll: 0,
            max_columns,
            presented: Default::default(),
        }
    }

    fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn rows(&self) -> &[Arc<HistoryDeletionRow>] {
        &self.rows
    }

    pub fn mark_pending(&mut self) {
        if self.ready {
            self.ready = false;
            self.invalidate_presentation();
        }
    }

    /// Show the edited query while awaiting results. Only a new view can pair
    /// the query with reviewable rows and their measured widths.
    pub fn set_pending_query(
        &mut self,
        query: String,
    ) {
        self.query = query;
        self.ready = false;
        self.invalidate_presentation();
    }

    pub(crate) fn max_columns(&self) -> (usize, usize) {
        self.max_columns
    }

    pub fn acknowledge_if_reviewable(
        &self,
        geometry: crate::card::ConsentGeometry,
        now: utils41::Instant,
    ) {
        let visible = self.ready
            && !self.query.trim().is_empty()
            && !self.rows.is_empty()
            && history_deletion_visible_rows(geometry) > 0;
        self.presented.acknowledge(geometry, visible, now);
    }

    pub fn was_presented_at(
        &self,
        geometry: crate::card::ConsentGeometry,
    ) -> bool {
        self.presented.is_presented_at(geometry)
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented.invalidate();
    }

    pub(crate) fn clear_presentation(&self) {
        self.presented.clear();
    }
}

const HEADER_ROWS: usize = 5;
const TEXT_CHECKPOINT_COLUMNS: usize = 32;
const MAX_GRAPHEME_BYTES: usize = 64;

struct HistoryReviewText {
    escaped: String,
    checkpoints: Vec<(usize, usize)>,
    width: usize,
}

impl HistoryReviewText {
    fn new(
        text: &str,
        escape_backslash: bool,
    ) -> Self {
        let mut escaped = String::with_capacity(text.len());
        for grapheme in text.graphemes(true) {
            for ch in grapheme.chars() {
                if grapheme.len() > MAX_GRAPHEME_BYTES && !ch.is_ascii() {
                    escaped.extend(ch.escape_unicode());
                } else if matches!(ch, '\'' | '"') || (ch == '\\' && !escape_backslash) {
                    escaped.push(ch);
                } else {
                    escaped.extend(ch.escape_debug());
                }
            }
        }
        let mut checkpoints = vec![(0, 0)];
        let mut width = 0;
        for (byte, grapheme) in escaped.grapheme_indices(true) {
            if width - checkpoints.last().unwrap().0 >= TEXT_CHECKPOINT_COLUMNS {
                checkpoints.push((width, byte));
            }
            width += crate::text::reserved_columns(grapheme);
        }
        Self {
            escaped,
            checkpoints,
            width,
        }
    }

    fn width(&self) -> usize {
        self.width
    }

    fn cells(
        &self,
        start: usize,
        columns: usize,
        fonts: &mut font41::FontSystem,
    ) -> Vec<SmolStr> {
        let start = start.min(self.width.saturating_sub(columns));
        let checkpoint = self.checkpoints.partition_point(|&(col, _)| col <= start) - 1;
        let (mut col, byte) = self.checkpoints[checkpoint];
        // Scroll positions are shared with the input thread. Once we locate
        // the first whole grapheme, pack the visible text at its actual width.
        let mut suffix = &self.escaped[byte..];
        for grapheme in suffix.graphemes(true) {
            if col >= start {
                break;
            }
            col += crate::text::reserved_columns(grapheme);
            suffix = &suffix[grapheme.len()..];
        }
        let padding = (col - start).min(columns);
        let mut cells = super::cells(fonts, suffix, columns - padding);
        if padding > 0 {
            cells.insert(0, SmolStr::default());
        }
        cells
    }
}

struct HistoryPanel {
    width: usize,
    top: f32,
    header_rows: usize,
    result_rows: usize,
}

fn history_panel(geometry: ConsentGeometry) -> HistoryPanel {
    let (cell_w, cell_h) = geometry.cell;
    let (surface_w, surface_h) = geometry.surface;
    let width = if cell_w > 0.0 {
        ((surface_w / cell_w) as usize).min(96)
    } else {
        0
    };
    let rows = if cell_h > 0.0 {
        ((surface_h - geometry.tab_bar_h) / cell_h) as usize
    } else {
        0
    };
    let header_rows = if rows > HEADER_ROWS {
        HEADER_ROWS
    } else {
        rows.min(3)
    };
    let margin = rows.saturating_sub(HEADER_ROWS + 1).min(3);
    let result_rows = if width >= 10 {
        rows.saturating_sub(header_rows + margin)
    } else {
        0
    };
    HistoryPanel {
        width,
        top: geometry.tab_bar_h + margin as f32 * cell_h,
        header_rows,
        result_rows,
    }
}

fn text_columns(panel_width: usize) -> (usize, usize) {
    let available = panel_width.saturating_sub(5);
    let command = (available * 2 / 3).min(available.saturating_sub(2));
    (command, available - command)
}

impl HistoryDeletionView {
    fn max_text_scroll(
        &self,
        panel_width: usize,
    ) -> usize {
        let (command_columns, cwd_columns) = text_columns(panel_width);
        let (command, cwd) = self.max_columns();
        command
            .saturating_sub(command_columns)
            .max(cwd.saturating_sub(cwd_columns))
    }

    pub fn pan_text(
        &mut self,
        geometry: ConsentGeometry,
        pan: HistoryDeletionPan,
    ) -> bool {
        let panel = history_panel(geometry);
        if panel.result_rows == 0 {
            return false;
        }
        let max_scroll = self.max_text_scroll(panel.width);
        let start = self.text_scroll.min(max_scroll);
        let next = match pan {
            HistoryDeletionPan::Columns(delta) => {
                start.saturating_add_signed(delta).min(max_scroll)
            }
            HistoryDeletionPan::Page { forward } => {
                let (command, cwd) = text_columns(panel.width);
                let step = command.min(cwd).saturating_sub(1).max(1);
                if forward {
                    start.saturating_add(step).min(max_scroll)
                } else {
                    start.saturating_sub(step)
                }
            }
            HistoryDeletionPan::Edge { forward } => {
                if forward {
                    max_scroll
                } else {
                    0
                }
            }
        };
        let changed = next != self.text_scroll;
        self.text_scroll = next;
        changed
    }
}

pub fn history_deletion_visible_rows(geometry: ConsentGeometry) -> usize {
    history_panel(geometry).result_rows
}

pub fn history_deletion(
    history_view: &HistoryDeletionView,
    layout: &FrameLayout,
    (surface_w, surface_h): (f32, f32),
    preedit: Option<&PreeditState>,
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let style = CardStyle::consent(layout.cell_h);
    let mut overlay = Overlay::default();
    let panel = history_panel(ConsentGeometry::from_layout(layout, (surface_w, surface_h)));
    if panel.width == 0 || panel.header_rows == 0 {
        return overlay;
    }
    let text_cells = panel.width.saturating_sub(4);
    let panel_w = panel.width as f32 * layout.cell_w;
    let panel_x = ((surface_w - panel_w) * 0.5).floor();
    let panel_y = panel.top;
    let rows = history_view.rows();
    let visible_rows = if history_view.is_ready() {
        rows.len().min(panel.result_rows)
    } else {
        0
    };
    let first_row = history_view
        .scroll
        .min(rows.len().saturating_sub(visible_rows));
    let panel_h = (visible_rows + panel.header_rows) as f32 * layout.cell_h;

    let border = style.border;
    let text_fg = style.text;
    let hint_fg = style.muted;

    overlay.card((panel_x, panel_y, panel_w, panel_h), &style);
    let label_x = panel_x + layout.cell_w;
    let resize = panel.result_rows == 0;
    let title = if resize {
        "Resize to review history"
    } else {
        "Filter history entries"
    };
    let label = |overlay: &mut Overlay, fonts: &mut font41::FontSystem, text: &str, row: usize| {
        overlay.label(
            super::truncated_cells(fonts, text, panel.width.saturating_sub(2)),
            label_x,
            panel_y + row as f32 * layout.cell_h,
            hint_fg,
        );
    };
    label(&mut overlay, fonts, title, 0);
    if panel.header_rows >= 2 && text_cells > 0 {
        overlay.item(
            (panel_x, panel_y + layout.cell_h, panel_w, layout.cell_h),
            &style,
            style.control,
        );
        QueryLine {
            x: label_x,
            y: panel_y + layout.cell_h,
            right: panel_x + panel_w,
            cols: text_cells,
        }
        .paint(
            &mut overlay,
            history_view.query(),
            preedit.filter(|state| state.field == PreeditField::HistoryFilter),
            layout,
            text_fg,
            fonts,
        );
    }
    let count = rows.len();
    let max_text_scroll = history_view.max_text_scroll(panel.width);
    let text_scroll = history_view.text_scroll.min(max_text_scroll);
    let pan_hint = if max_text_scroll > 0 {
        "←/→ pan. "
    } else {
        ""
    };
    if panel.header_rows == HEADER_ROWS {
        let instructions = if resize {
            "Resize to review results. Escape cancels.".to_owned()
        } else if history_view.is_ready() {
            format!("{pan_hint}Enter reviews deletion. Escape cancels.")
        } else {
            "Results unavailable. Escape cancels.".to_owned()
        };
        label(&mut overlay, fonts, &instructions, 2);
        if history_view.is_ready() {
            let status = if max_text_scroll > 0 {
                format!(
                    "{count} matches · Pan {text_scroll}/{max_text_scroll} · Shift: page · \
                     Home/End"
                )
            } else {
                format!("{count} matches")
            };
            label(&mut overlay, fonts, &status, 3);
        }
        overlay.rect(
            (
                panel_x + 1.0,
                panel_y + 4.0 * layout.cell_h,
                (panel_w - 2.0).max(0.0),
                1.0,
            ),
            border,
        );
    } else if panel.header_rows >= 3 {
        let instructions = if resize {
            "Resize to see results. Esc cancels.".to_owned()
        } else if history_view.is_ready() {
            format!("{pan_hint}{count} matches. Enter reviews. Esc cancels.")
        } else {
            "Results unavailable. Esc cancels.".to_owned()
        };
        label(&mut overlay, fonts, &instructions, 2);
    }

    let (command_cells, cwd_cells) = text_columns(panel.width);
    for (visible_idx, entry) in rows.iter().skip(first_row).take(visible_rows).enumerate() {
        let row_y = panel_y + (visible_idx + panel.header_rows) as f32 * layout.cell_h;
        overlay.item(
            (panel_x, row_y, panel_w, layout.cell_h),
            &style,
            style.control,
        );
        overlay.labels.extend([
            Label {
                cells: entry.command.cells(text_scroll, command_cells, fonts),
                x: label_x,
                y: row_y,
                color: text_fg,
                round_y_up: false,
                text_band: None,
            },
            Label {
                cells: entry.cwd.cells(text_scroll, cwd_cells, fonts),
                x: panel_x + (command_cells + 2) as f32 * layout.cell_w,
                y: row_y,
                color: hint_fg,
                round_y_up: false,
                text_band: None,
            },
        ]);
    }

    render_history_deletion_scrollbar(
        history_view,
        first_row,
        visible_rows,
        panel_x + panel_w - layout.cell_w,
        panel_y + panel.header_rows as f32 * layout.cell_h,
        layout.cell_w,
        layout.cell_h,
        &style,
        &mut overlay,
    );
    overlay
}

fn render_history_deletion_scrollbar(
    history_view: &HistoryDeletionView,
    first_row: usize,
    visible_rows: usize,
    x: f32,
    y: f32,
    cell_w: f32,
    cell_h: f32,
    style: &CardStyle,
    overlay: &mut Overlay,
) {
    let visible = visible_rows;
    let total = history_view.rows().len();
    if visible == 0 || total <= visible {
        return;
    }
    let track_h = visible as f32 * cell_h;
    let track_w = (cell_w * 0.18).max(2.0);
    let track_x = x + (cell_w - track_w) * 0.5;
    overlay.rect((track_x, y, track_w, track_h), style.border);

    let thumb_h = (track_h * visible as f32 / total as f32).max(cell_h * 0.45);
    let max_start = total.saturating_sub(visible).max(1);
    let scroll_ratio = first_row as f32 / max_start as f32;
    let thumb_y = y + (track_h - thumb_h).max(0.0) * scroll_ratio;
    overlay.rect((track_x, thumb_y, track_w, thumb_h), style.muted);
}

#[test]
fn compact_history_review_paints_whole_result_rows_and_can_scroll() {
    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 12.0,
        gutter_px: 0.0,
        tab_bar_h: 24.0,
        block_y_offset: 0.0,
        sticky_prompt_at_top: false,
    };
    let mut view = HistoryDeletionView::new(
        "cargo".into(),
        ["cargo test", "cargo build"]
            .map(|command| crate::HistoryDeletionRow::new(command, "/tmp").into())
            .into(),
    );
    let mut result_labels = |size, scroll| {
        view.scroll = scroll;
        let geometry = ConsentGeometry {
            cell: (8.0, 16.0),
            surface: size,
            tab_bar_h: 24.0,
        };
        view.acknowledge_if_reviewable(geometry, utils41::Instant::now());
        let overlay = history_deletion(&view, &layout, size, None, &mut super::test_fonts());
        let labels: Vec<_> = overlay
            .labels
            .iter()
            .filter(|label| label.y >= 72.0)
            .map(|label| {
                assert!(label.y + layout.cell_h <= size.1);
                label.cells.concat()
            })
            .collect();
        assert_eq!(view.was_presented_at(geometry), !labels.is_empty());
        labels
    };
    assert_eq!(result_labels((640.0, 88.0), 0), ["cargo test", "/tmp"]);
    assert_eq!(result_labels((640.0, 88.0), 1), ["cargo build", "/tmp"]);
    assert!(result_labels((640.0, 87.0), 0).is_empty());
    assert!(result_labels((79.0, 88.0), 0).is_empty());
}

#[test]
fn panning_reaches_both_escaped_tails_in_a_compact_review() {
    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 12.0,
        gutter_px: 0.0,
        tab_bar_h: 24.0,
        block_y_offset: 0.0,
        sticky_prompt_at_top: false,
    };
    let geometry = ConsentGeometry {
        cell: (8.0, 16.0),
        surface: (104.0, 88.0),
        tab_bar_h: 24.0,
    };
    let mut view = HistoryDeletionView::new(
        "echo".into(),
        [crate::HistoryDeletionRow::new("echo \r\n\t\x1b\\🍋", "/tmp/\\x80\nDIR").into()].into(),
    );
    let labels = |view: &HistoryDeletionView| {
        let overlay = history_deletion(
            view,
            &layout,
            geometry.surface,
            None,
            &mut super::test_fonts(),
        );
        let labels: Vec<_> = overlay
            .labels
            .iter()
            .filter(|label| label.y == 72.0)
            .collect();
        assert_eq!(labels.len(), 2);
        assert!(labels[0].cells.len() <= 5);
        assert!(labels[1].cells.len() <= 3);
        (labels[0].cells.concat(), labels[1].cells.concat())
    };
    assert_eq!(labels(&view), ("echo ".into(), "/tm".into()));
    assert!(!view.was_presented_at(geometry));
    view.acknowledge_if_reviewable(geometry, utils41::Instant::now());
    let mut command = String::new();
    let mut cwd = String::new();
    loop {
        let (command_window, cwd_window) = labels(&view);
        command.extend(command_window.chars().take(1));
        cwd.extend(cwd_window.chars().take(1));
        if !view.pan_text(geometry, HistoryDeletionPan::Columns(1)) {
            assert_eq!(command_window, r"}\\🍋");
            assert_eq!(cwd_window, "DIR");
            break;
        }
    }
    assert!(command.starts_with(r"echo \r\n\t\u{1b}"));
    assert!(cwd.starts_with(r"/tmp/\x80\n"));
    assert!(view.was_presented_at(geometry));
    assert!(view.pan_text(geometry, HistoryDeletionPan::Edge { forward: false }));
    assert_eq!(labels(&view), ("echo ".into(), "/tm".into()));
    assert!(view.pan_text(geometry, HistoryDeletionPan::Page { forward: true }));
    assert_eq!(view.text_scroll, 2);
}

#[test]
fn history_windows_pack_visible_text_using_the_current_font() {
    let text = HistoryReviewText::new("a\u{2026}bc", true);
    let mut fonts = font41::FontSystem::embedded(18.0, 1);
    fonts.set_cell_dimensions(10, fonts.cell_height()).unwrap();
    assert_eq!(text.cells(0, 3, &mut fonts), ["a", "\u{2026}", "b"]);
    fonts.set_cell_dimensions(5, fonts.cell_height()).unwrap();
    assert_eq!(text.cells(0, 3, &mut fonts), ["a", "\u{2026}", ""]);
    assert_eq!(text.cells(2, 3, &mut fonts), ["", "b", "c"]);
}

#[test]
fn long_text_windows_use_checkpoints_and_keep_wide_glyphs_whole() {
    let mut fonts = super::test_fonts();
    let prefix = "🇺🇦界".repeat(20_000);
    let text = HistoryReviewText::new(&format!("{prefix}END"), true);
    let cells = crate::text::chrome_cells(&prefix, usize::MAX);
    let boundary = cells.len();
    assert_eq!(text.width(), boundary + 3);
    assert!(text.checkpoints.last().unwrap().0 > boundary - TEXT_CHECKPOINT_COLUMNS);
    assert_eq!(text.cells(boundary, 3, &mut fonts).concat(), "END");
    let split = text.cells(boundary - 1, 3, &mut fonts);
    assert_eq!(split, ["", "E", "N"]);
    let oversized_cluster = "\u{903}".repeat(128);
    let text = HistoryReviewText::new(&format!("{oversized_cluster}END"), true);
    assert!(!text.escaped.contains('\u{903}'));
    assert_eq!(text.cells(usize::MAX, 3, &mut fonts).concat(), "END");
}

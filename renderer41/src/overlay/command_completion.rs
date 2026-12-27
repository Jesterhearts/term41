use std::borrow::Cow;
use std::sync::Arc;

use command_data41::CommandLineView;
use palette::Srgb;
use palette::color_difference::Wcag21RelativeContrast;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::selection::CapturedSelection;
use unicode_segmentation::UnicodeSegmentation;

use super::Label;
use crate::card::CardPaint;
use crate::card::CardStyle;
use crate::card::card_item_paint;
use crate::card::card_paint;
use crate::layout::FrameLayout;
use crate::layout::command_completion_layout;
use crate::layout::command_completion_popup;
use crate::paint::resolve_painted_cell;
use crate::paint::terminal_base_background;
use crate::text::blend;
use crate::text::has_text_contrast;

pub enum CompletionPaint {
    Rects(Vec<CardPaint>),
    Label {
        label: Label,
        background: Srgb<u8>,
        ghost: bool,
    },
}

struct CompletionPopupGeometry<'a> {
    candidates: &'a [String],
    selected_index: usize,
    first_index: usize,
    visible_rows: usize,
    list_cells: usize,
    rect: (f32, f32, f32, f32),
    completion_y: f32,
}

fn resolve_completion_popup<'a>(
    snap: &TermSnapshot,
    completion: &crate::layout::CommandCompletionLayout,
    editor: &'a CommandLineView,
    layout: &FrameLayout,
    inline_drawn: bool,
    mut measure: impl FnMut(&str) -> usize,
) -> Option<CompletionPopupGeometry<'a>> {
    let preview = editor.completion.as_ref().filter(|text| !text.is_empty());
    let (candidates, selected_index) = if editor.candidates.is_empty() {
        let preview = preview.filter(|_| !inline_drawn)?;
        (std::slice::from_ref(preview), 0)
    } else {
        (editor.candidates.as_slice(), editor.candidate_index)
    };
    let (list_y, visible_rows) =
        command_completion_popup(completion, candidates.len(), snap, layout)?;
    let first_index = selected_index
        .saturating_add(1)
        .saturating_sub(visible_rows)
        .min(candidates.len() - visible_rows);
    let list_cells = candidates
        .iter()
        .map(|candidate| {
            candidate
                .graphemes(true)
                .take(snap.viewport_cols as usize)
                .map(&mut measure)
                .sum::<usize>()
                + 2
        })
        .max()
        .unwrap_or(1)
        .min(snap.viewport_cols as usize);
    if list_cells == 0 {
        return None;
    }
    let list_w = list_cells as f32 * layout.cell_w;
    let list_h = visible_rows as f32 * layout.cell_h;
    let list_x = completion
        .x
        .min(layout.gutter_px + snap.viewport_cols as f32 * layout.cell_w - list_w);
    Some(CompletionPopupGeometry {
        candidates,
        selected_index,
        first_index,
        visible_rows,
        list_cells,
        rect: (list_x, list_y, list_w, list_h),
        completion_y: completion.y,
    })
}

fn pixel_aligned_rect((x, y, w, h): (f32, f32, f32, f32)) -> Option<(f32, f32, f32, f32)> {
    let left = x.round();
    let top = y.round();
    let width = (x + w).round() - left;
    let height = (y + h).round() - top;
    (width > 0.0 && height > 0.0).then_some((left, top, width, height))
}

fn caret_row_with_selection<'a>(
    snap: &'a TermSnapshot,
    selection: Option<&CapturedSelection>,
    row: u32,
) -> Option<Cow<'a, RowSnapshot>> {
    let incoming = snap.rows.iter().find(|r| r.screen_row == row)?;
    if let Some(mask) = selection.and_then(|sel| sel.highlight_mask(incoming)) {
        let mut highlighted = (**incoming).clone();
        highlighted.selected = mask;
        Some(Cow::Owned(highlighted))
    } else {
        Some(Cow::Borrowed(incoming.as_ref()))
    }
}

/// Return the pixel-aligned bounding box `(x, y, width, height)` of the
/// command completion candidate popup in `layout`'s coordinate space when one
/// would be drawn for `editor` on `snap`. Shares the exact layout computation
/// used by [`command_completion`], including captured selection highlights on
/// the caret row and font-measured glyph widths when `fonts` is provided.
pub fn command_completion_popup_rect(
    snap: &TermSnapshot,
    selection: Option<&CapturedSelection>,
    editor: &CommandLineView,
    layout: &FrameLayout,
    mut fonts: Option<&mut font41::FontSystem>,
) -> Option<(f32, f32, f32, f32)> {
    let editor = crate::layout::visible_command_editor(Some(editor), snap)?;
    let (row, col) = snap.input_caret?;
    let caret_row = caret_row_with_selection(snap, selection, row);
    let caret_ref = caret_row.as_deref();
    let completion = command_completion_layout(snap, layout, (row, col), caret_ref);
    let preview = editor.completion.as_ref().filter(|text| !text.is_empty());
    let inline_drawn = preview
        .filter(|_| editor.cursor == editor.text.len())
        .is_some_and(|text| {
            let cells = match fonts.as_deref_mut() {
                Some(fonts) => super::truncated_cells(fonts, text, completion.cols),
                None => crate::text::measured_cells(
                    text,
                    completion.cols,
                    crate::text::reserved_columns,
                ),
            };
            inline_preview_background(snap, caret_ref, col, cells.len()).is_some()
        });
    let popup = match fonts {
        Some(fonts) => {
            resolve_completion_popup(snap, &completion, editor, layout, inline_drawn, |g| {
                super::columns(fonts, g)
            })
        }
        None => resolve_completion_popup(
            snap,
            &completion,
            editor,
            layout,
            inline_drawn,
            crate::text::reserved_columns,
        ),
    }?;
    pixel_aligned_rect(popup.rect)
}

/// Paint operations in order: ghost text, popup card, then each candidate.
/// The order preserves how the software painter composites overlapping layers.
/// `rows` is the screen-indexed render cache, including captured highlights.
pub fn command_completion(
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    editor: &CommandLineView,
    layout: &FrameLayout,
    style: &CardStyle,
    fonts: &mut font41::FontSystem,
) -> Vec<CompletionPaint> {
    let Some((row, col)) = snap.input_caret else {
        return Vec::new();
    };
    let caret_row = rows
        .get(row as usize)
        .filter(|cached| cached.screen_row == row)
        .or_else(|| snap.rows.iter().find(|incoming| incoming.screen_row == row))
        .map(Arc::as_ref);
    let completion = command_completion_layout(snap, layout, (row, col), caret_row);
    let mut paint = Vec::new();
    let preview = editor.completion.as_ref().filter(|text| !text.is_empty());
    if let Some(text) = preview.filter(|_| editor.cursor == editor.text.len()) {
        paint.extend(inline_preview(
            snap,
            caret_row,
            col,
            &completion,
            text,
            fonts,
        ));
    }
    let Some(popup) =
        resolve_completion_popup(snap, &completion, editor, layout, !paint.is_empty(), |g| {
            super::columns(fonts, g)
        })
    else {
        return paint;
    };
    let (list_x, list_y, list_w, _) = popup.rect;
    let label_indent = usize::from(popup.list_cells > 1);
    let card = completion_card(popup.rect, popup.completion_y, snap, layout, style);
    paint.push(CompletionPaint::Rects(card));
    for (row, candidate) in popup.candidates
        [popup.first_index..popup.first_index + popup.visible_rows]
        .iter()
        .enumerate()
    {
        let y = list_y + row as f32 * layout.cell_h;
        let color = if popup.first_index + row == popup.selected_index {
            paint.push(CompletionPaint::Rects(card_item_paint(
                (list_x, y, list_w, layout.cell_h),
                style,
                style.highlight,
            )));
            style.text
        } else {
            style.muted
        };
        paint.push(CompletionPaint::Label {
            label: Label::new(
                super::truncated_cells(fonts, candidate, popup.list_cells - label_indent),
                list_x + label_indent as f32 * layout.cell_w,
                y,
                color,
            ),
            background: style.surface,
            ghost: false,
        });
    }
    paint
}

fn completion_card(
    rect: (f32, f32, f32, f32),
    caret_y: f32,
    snap: &TermSnapshot,
    layout: &FrameLayout,
    style: &CardStyle,
) -> Vec<CardPaint> {
    let (top, bottom) = if rect.1 < caret_y {
        (layout.tab_bar_h, caret_y)
    } else {
        (
            caret_y + layout.cell_h,
            layout.tab_bar_h + snap.viewport_rows as f32 * layout.cell_h,
        )
    };
    let [top, bottom] = [top, bottom].map(|edge| crate::paint::pixel_edge(edge) as f32);
    let mut card = card_paint(rect, style);
    card.retain_mut(|span| {
        let (_, y, _, h) = span.rect;
        let clipped_y = y.max(top);
        let clipped_h = (y + h).min(bottom) - clipped_y;
        span.rect.1 = clipped_y;
        span.rect.3 = clipped_h;
        clipped_h > 0.0
    });
    card
}

fn inline_preview(
    snap: &TermSnapshot,
    row: Option<&RowSnapshot>,
    column: u32,
    completion: &crate::layout::CommandCompletionLayout,
    text: &str,
    fonts: &mut font41::FontSystem,
) -> Option<CompletionPaint> {
    let cells = super::truncated_cells(fonts, text, completion.cols);
    let background = inline_preview_background(snap, row, column, cells.len())?;
    Some(CompletionPaint::Label {
        label: Label::new(
            cells,
            completion.x,
            completion.y,
            inline_preview_color(background),
        ),
        background,
        ghost: true,
    })
}

fn inline_preview_color(background: Srgb<u8>) -> Srgb<u8> {
    let muted = Srgb::new(125, 136, 155);
    if has_text_contrast(muted, background) {
        return muted;
    }

    // Restore contrast without losing the muted tint if a midpoint works.
    let black = Srgb::new(0, 0, 0);
    let white = Srgb::new(255, 255, 255);
    let bg = background.into_format::<f32>();
    let endpoint =
        if bg.relative_contrast(black.into_format()) >= bg.relative_contrast(white.into_format()) {
            black
        } else {
            white
        };
    let tinted = blend(muted, endpoint, 0.5);
    if has_text_contrast(tinted, background) {
        tinted
    } else {
        endpoint
    }
}

fn inline_preview_background(
    snap: &TermSnapshot,
    row: Option<&RowSnapshot>,
    col: u32,
    cells: usize,
) -> Option<Srgb<u8>> {
    if cells == 0 {
        return None;
    }
    let base = terminal_base_background(snap);
    let Some(row) = row else {
        return Some(base);
    };
    let start = col as usize;
    let columns_per_cell = usize::from(row.line_attr.text_layout().0.columns_per_cell());
    let mut background = None;
    for col in start..start + cells.div_ceil(columns_per_cell) {
        if row.cells.get(col).is_some_and(|cell| cell != " ") || row.sized_text_at(col).is_some() {
            return None;
        }
        let cell_background = if col < row.cells.len() {
            resolve_painted_cell(snap, row, row.screen_row, col as u32, None, false)
                .fill_bg
                .map_or(base, terminal41::BackgroundColor::rgb)
        } else {
            base
        };
        // Mixed backgrounds need a popup for consistent contrast.
        if *background.get_or_insert(cell_background) != cell_background {
            return None;
        }
    }
    background
}

#[cfg(test)]
mod tests {
    use command_data41::CommandEditorCursorStyle;
    use commands41::CommandEditor;
    use commands41::EditOutcome;
    use commands41::EditorInput;
    use commands41::EditorSettings;
    use commands41::apply_input;
    use commands41::set_cursor;
    use terminal41::selection::CapturedSelection;
    use terminal41::selection::SelectionMode;
    use terminal41::terminal_snapshot_buffer;
    use terminal41::test_support::TestTerm;
    use view41::ViewId;

    use super::*;
    use crate::Overlays;
    use crate::PreeditField;
    use crate::PreeditState;
    use crate::RecordingPopup;
    use crate::overlay::test_fonts;
    use crate::row_cache::SnapshotRows;

    fn paint_snapshot_completion(
        snap: &TermSnapshot,
        editor: &CommandLineView,
        layout: &FrameLayout,
        style: &CardStyle,
    ) -> Vec<CompletionPaint> {
        command_completion(snap, &[], editor, layout, style, &mut test_fonts())
    }

    fn completion_fixture() -> (TermSnapshot, FrameLayout, CommandLineView) {
        let mut term = TestTerm::new(4, 4, 0, 16, 8);
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = (**snapshots.read()).clone();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let editor = CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: Some("\u{754c}".into()),
            candidates: vec!["\u{754c}\u{8a9e}abc".into(), "next".into()],
            candidate_index: 1,
        };
        (snap, layout, editor)
    }

    #[test]
    fn menus_hide_all_completion_paint_without_changing_the_editor_view() {
        let (mut snap, layout, editor) = completion_fixture();
        snap.input_caret = Some((2, 1));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        for menu_open in [false, true, false] {
            let visible = Overlays::default()
                .resolve()
                .resolve_chrome(&snap, false, menu_open.then_some(()), None, Some(&editor))
                .completion_editor;
            let paint = visible
                .map(|editor| paint_snapshot_completion(&snap, editor, &layout, &style))
                .unwrap_or_default();
            if menu_open {
                assert!(paint.is_empty());
            } else {
                assert!(std::ptr::eq(visible.unwrap(), &editor));
                assert!(
                    paint
                        .iter()
                        .any(|op| matches!(op, CompletionPaint::Rects(rects) if !rects.is_empty()))
                );
                for ghost in [true, false] {
                    assert!(paint.iter().any(|op| matches!(op, CompletionPaint::Label { ghost: is_ghost, .. } if *is_ghost == ghost)));
                }
            }
        }
    }

    #[test]
    fn recording_confirmation_hides_ghost_text_and_candidates_until_dismissed() {
        let (mut snap, layout, editor) = completion_fixture();
        snap.viewport_cols = 40;
        snap.input_caret = Some((2, 14));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let confirmation = RecordingPopup::new(vec![
            "Start recording this session?".into(),
            "Enter: start recording".into(),
        ]);
        let prompt = crate::overlay::recording_popup(
            &confirmation,
            &layout,
            (332.0, 88.0),
            &mut test_fonts(),
        );
        let overlaps_prompt = |label: &Label| {
            prompt.rects.iter().any(|span| {
                let (x, y, w, h) = span.rect;
                span.alpha == 255
                    && x <= label.x
                    && label.x < x + w
                    && y <= label.y
                    && label.y < y + h
            })
        };
        for active in [false, true, false] {
            let overlays = Overlays {
                dialog: active.then(|| crate::Dialog::Recording(confirmation.clone())),
                ..Overlays::default()
            };
            let paint = overlays
                .resolve()
                .resolve_chrome(&snap, false, None::<()>, None, Some(&editor))
                .completion_editor
                .map(|editor| paint_snapshot_completion(&snap, editor, &layout, &style))
                .unwrap_or_default();
            if active {
                assert!(paint.is_empty());
            } else {
                for ghost in [true, false] {
                    assert!(paint.iter().any(|op| matches!(op, CompletionPaint::Label {
                        label,
                        ghost: label_is_ghost,
                        ..
                    } if *label_is_ghost == ghost && overlaps_prompt(label))));
                }
                assert!(
                    paint
                        .iter()
                        .any(|op| matches!(op, CompletionPaint::Rects(rects) if !rects.is_empty()))
                );
            }
        }
    }

    #[test]
    fn terminal_preedit_hides_ghost_text_and_candidates_until_cleared() {
        let (mut snap, layout, editor) = completion_fixture();
        snap.input_caret = Some((3, 1));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let active = PreeditState {
            text: "\u{754c}".into(),
            cursor: None,
            field: PreeditField::Terminal,
        };
        let empty = PreeditState::default();
        let find = PreeditState {
            field: PreeditField::Find,
            ..active.clone()
        };
        let palette = PreeditState {
            field: PreeditField::CommandPalette,
            ..active.clone()
        };
        let history = PreeditState {
            field: PreeditField::HistoryFilter,
            ..active.clone()
        };

        for (preedit, hidden) in [
            (None, false),
            (Some(&active), true),
            (None, false),
            (Some(&empty), false),
            (Some(&find), false),
            (Some(&palette), false),
            (Some(&history), false),
        ] {
            let overlays = Overlays {
                preedit: preedit.cloned(),
                ..Overlays::default()
            };
            let paint = overlays
                .resolve()
                .resolve_chrome(&snap, false, None::<()>, None, Some(&editor))
                .completion_editor
                .map(|editor| paint_snapshot_completion(&snap, editor, &layout, &style))
                .unwrap_or_default();
            if hidden {
                assert!(paint.is_empty());
            } else {
                assert!(matches!(
                    paint.as_slice(),
                    [
                        CompletionPaint::Label { label: ghost, ghost: true, .. },
                        CompletionPaint::Rects(card),
                        CompletionPaint::Label { ghost: false, .. },
                        CompletionPaint::Rects(highlight),
                        CompletionPaint::Label { label: selected, ghost: false, .. },
                    ] if ghost.cells.concat() == "\u{754c}"
                        && selected.cells.concat() == "ne\u{2026}"
                        && selected.color == style.text
                        && !card.is_empty()
                        && !highlight.is_empty()
                ));
            }
        }
    }

    #[test]
    fn narrow_popup_clips_wide_labels_and_opens_above_the_bottom_cursor() {
        let (mut snap, layout, editor) = completion_fixture();
        snap.input_caret = Some((3, 3));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = paint_snapshot_completion(&snap, &editor, &layout, &style);
        let [
            CompletionPaint::Label { label: ghost, .. },
            CompletionPaint::Rects(card),
            CompletionPaint::Label { label: first, .. },
            CompletionPaint::Rects(highlight),
            CompletionPaint::Label {
                label: selected, ..
            },
        ] = paint.as_slice()
        else {
            panic!("expected ghost, card, two labels, and one highlight");
        };
        assert_eq!(
            (ghost.x, ghost.y, ghost.cells.concat().as_str()),
            (36.0, 72.0, "\u{2026}")
        );
        assert!(
            card.iter()
                .any(|span| span.rect.0 == 12.0 && span.rect.2 == 32.0)
        );
        assert_eq!((first.x, first.y, first.cells.len()), (20.0, 40.0, 3));
        assert_eq!(first.cells.concat(), "\u{754c}\u{2026}");
        assert_eq!(first.color, style.muted);
        assert_eq!((selected.x, selected.y), (20.0, 56.0));
        assert_eq!(selected.cells.concat(), "ne\u{2026}");
        assert_eq!(selected.color, style.text);
        assert!(!highlight.is_empty());
        assert!(highlight.iter().all(|span| span.color == style.highlight));
    }

    #[test]
    fn short_popup_keeps_the_selected_candidate_off_the_cursor_row() {
        let (mut snap, mut layout, mut editor) = completion_fixture();
        snap.viewport_rows = 2;
        snap.input_caret = Some((0, 3));
        editor.candidates = ["one", "two", "end"].map(String::from).into();
        editor.candidate_index = 2;
        let style = CardStyle::new(&snap.palette, layout.cell_h);

        for (block_offset, cursor_y, list_y) in [(0.0, 24.0, 40.0), (16.0, 40.0, 24.0)] {
            layout.block_y_offset = block_offset;
            let paint = paint_snapshot_completion(&snap, &editor, &layout, &style);
            let [
                CompletionPaint::Label {
                    label: ghost,
                    ghost: true,
                    ..
                },
                CompletionPaint::Rects(card),
                CompletionPaint::Rects(highlight),
                CompletionPaint::Label {
                    label: selected,
                    ghost: false,
                    ..
                },
            ] = paint.as_slice()
            else {
                panic!("expected ghost, card, highlight, and only the selected label");
            };
            assert_eq!(ghost.y, cursor_y);
            assert_eq!(selected.y, list_y);
            assert_eq!(selected.cells.concat(), "end");
            assert_eq!(selected.color, style.text);
            assert!(!card.is_empty());
            assert!(!highlight.is_empty());
            assert!(card.iter().chain(highlight).all(|span| {
                let (_, y, _, h) = span.rect;
                y >= list_y && y + h <= list_y + layout.cell_h
            }));
        }
    }

    #[test]
    fn single_completion_previews_off_the_shell_row_and_can_still_be_accepted() {
        let (_, layout, _) = completion_fixture();
        let mut term = TestTerm::new(32, 4, 0, 16, 8);
        term.process(b"\x1b[4;1H$ cat rep tail\x1b[5D");
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.cursor, Some((3, 9)));
        assert_eq!(snap.rows[3].cells[9..14].concat(), " tail");
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let settings = EditorSettings {
            completion_words: ["report.txt".into()].into(),
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat rep tail".into()),
            &settings,
        );
        set_cursor(&mut editor, "cat rep".len());
        let view = editor.displayed_view(&settings);
        assert!(view.candidates.is_empty());
        let paint = paint_snapshot_completion(snap, &view, &layout, &style);
        let [
            CompletionPaint::Rects(card),
            CompletionPaint::Rects(highlight),
            CompletionPaint::Label {
                label,
                ghost: false,
                ..
            },
        ] = paint.as_slice()
        else {
            panic!("expected a single completion in a separate popup");
        };
        let cursor_y = layout.tab_bar_h + 3.0 * layout.cell_h;
        assert_eq!(label.cells.concat(), "ort.txt");
        assert_eq!(label.y, cursor_y - layout.cell_h);
        assert!(
            card.iter()
                .chain(highlight)
                .all(|span| span.rect.1 + span.rect.3 <= cursor_y)
        );
        for input in [EditorInput::MoveRight, EditorInput::Complete] {
            let mut editor = editor.clone();
            assert_eq!(
                apply_input(&mut editor, input, &settings),
                EditOutcome::Updated
            );
            let accepted = editor.view(&settings);
            assert_eq!(accepted.text, "cat report.txt tail");
            assert_eq!(accepted.cursor, "cat report.txt".len());
        }
    }

    #[test]
    fn single_inline_completion_stays_visible_when_osc_background_matches_its_usual_color() {
        let (_, layout, mut editor) = completion_fixture();
        editor.completion = Some("ort".into());
        editor.candidates.clear();
        let mut term = TestTerm::new(16, 1, 0, 16, 8);
        term.process(b"\x1b]11;#7D889B\x07$ cat rep");
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.palette.bg, Srgb::new(125, 136, 155));
        let style = CardStyle::new(&snap.palette, layout.cell_h);

        let paint = paint_snapshot_completion(snap, &editor, &layout, &style);
        let [
            CompletionPaint::Label {
                label,
                background,
                ghost: true,
            },
        ] = paint.as_slice()
        else {
            panic!("expected a single inline completion");
        };
        assert_eq!(label.cells.concat(), "ort");
        assert_eq!(*background, snap.palette.bg);
        assert!(has_text_contrast(label.color, *background));
    }

    #[test]
    fn single_inline_completion_contrasts_with_sgr_background_on_blank_cells() {
        let (_, layout, mut editor) = completion_fixture();
        editor.completion = Some("ort".into());
        editor.candidates.clear();
        let mut term = TestTerm::new(16, 1, 0, 16, 8);
        term.process(b"$ cat rep\x1b[48;2;125;136;155m   \x1b[0m\x1b[1;10H");
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let style = CardStyle::new(&snap.palette, layout.cell_h);

        let paint = paint_snapshot_completion(snap, &editor, &layout, &style);
        let [
            CompletionPaint::Label {
                label,
                background,
                ghost: true,
            },
        ] = paint.as_slice()
        else {
            panic!("expected a single inline completion");
        };
        assert_eq!(label.cells.concat(), "ort");
        assert_eq!(*background, Srgb::new(125, 136, 155));
        assert!(has_text_contrast(label.color, *background));
    }

    #[test]
    fn single_completion_uses_the_popup_across_mixed_cell_backgrounds() {
        let (_, layout, mut editor) = completion_fixture();
        editor.completion = Some("ort".into());
        editor.candidates.clear();
        let mut term = TestTerm::new(16, 4, 0, 16, 8);
        term.process(b"$ cat rep \x1b[48;2;125;136;155m  \x1b[0m\x1b[1;10H");
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let style = CardStyle::new(&snap.palette, layout.cell_h);

        let paint = paint_snapshot_completion(snap, &editor, &layout, &style);
        assert!(matches!(
            paint.as_slice(),
            [CompletionPaint::Rects(_), CompletionPaint::Rects(_), CompletionPaint::Label {
                label, ghost: false, ..
            }] if label.cells.concat() == "ort"
        ));
    }

    #[test]
    fn captured_highlight_moves_inline_completion_to_popup_until_cleared() {
        let (_, layout, mut editor) = completion_fixture();
        editor.completion = Some("ort".into());
        editor.candidates.clear();
        let mut term = TestTerm::new(16, 4, 0, 16, 8);
        term.process(b"$ cat rep   tail\x1b[1;10H");
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.input_caret, Some((0, 9)));
        assert!(!snap.rows[0].selected.get(9).copied().unwrap_or(false));
        let selection = Arc::new(
            CapturedSelection::start(snap.clone(), 0, 8, SelectionMode::Char)
                .unwrap()
                .extend(
                    snap.clone(),
                    0,
                    9,
                    terminal41::selection::SelectionExtend::Drag,
                )
                .unwrap(),
        );
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let mut rows = SnapshotRows::default();
        let mut fonts = test_fonts();

        for selection in [None, Some(&selection), None] {
            rows.update_with_selection(ViewId(1), snap, selection);
            assert_eq!(
                rows.rows()[0].selected.get(9).copied().unwrap_or(false),
                selection.is_some()
            );
            let paint = command_completion(snap, rows.rows(), &editor, &layout, &style, &mut fonts);
            let popup_rect = command_completion_popup_rect(
                snap,
                selection.map(Arc::as_ref),
                &editor,
                &layout,
                Some(&mut fonts),
            );
            assert_eq!(popup_rect.is_some(), selection.is_some());
            if selection.is_some() {
                assert!(matches!(
                    paint.as_slice(),
                    [
                        CompletionPaint::Rects(_),
                        CompletionPaint::Rects(_),
                        CompletionPaint::Label { label, ghost: false, .. },
                    ] if label.cells.concat() == "ort"
                ));
            } else {
                assert!(matches!(
                    paint.as_slice(),
                    [CompletionPaint::Label { label, ghost: true, .. }]
                        if label.cells.concat() == "ort"
                ));
            }
        }
    }

    #[test]
    fn existing_popup_keeps_the_active_candidate_without_painting_inline() {
        let (mut snap, layout, mut editor) = completion_fixture();
        snap.input_caret = Some((0, 1));
        editor.text = "foo  later".into();
        editor.cursor = "foo".len();
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = paint_snapshot_completion(&snap, &editor, &layout, &style);
        assert!(matches!(
            paint.as_slice(),
            [
                CompletionPaint::Rects(_),
                CompletionPaint::Label { ghost: false, .. },
                CompletionPaint::Rects(_),
                CompletionPaint::Label { label, ghost: false, .. },
            ] if label.cells.concat() == "ne\u{2026}" && label.color == style.text
        ));

        snap.viewport_rows = 1;
        assert!(paint_snapshot_completion(&snap, &editor, &layout, &style).is_empty());
    }

    #[test]
    fn inline_preview_checks_live_cells_even_when_the_cursor_is_hidden() {
        let (_, layout, mut editor) = completion_fixture();
        editor.text = "cat rep".into();
        editor.cursor = editor.text.len();
        editor.completion = Some("ort".into());
        editor.candidates.clear();
        let mut term = TestTerm::new(16, 4, 0, 16, 8);
        term.process(b"$ cat rep   right\x1b[1;10H\x1b[?25l");
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        assert_eq!(snap.cursor, None);
        assert_eq!(snap.input_caret, Some((0, 9)));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = paint_snapshot_completion(snap, &editor, &layout, &style);
        assert!(
            matches!(paint.as_slice(), [CompletionPaint::Label { label, ghost: true, .. }] if label.cells.concat() == "ort")
        );

        editor.completion = Some("ort.txt".into());
        let paint = paint_snapshot_completion(snap, &editor, &layout, &style);
        assert!(
            matches!(paint.as_slice(), [CompletionPaint::Rects(_), CompletionPaint::Rects(_), CompletionPaint::Label { label, ghost: false, .. }] if label.cells.concat() == "ort.txt")
        );
    }

    #[test]
    fn single_column_popup_still_displays_a_preview() {
        let (mut snap, layout, mut editor) = completion_fixture();
        snap.viewport_cols = 1;
        snap.input_caret = Some((0, 0));
        editor.text = " later".into();
        editor.candidates.clear();
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = paint_snapshot_completion(&snap, &editor, &layout, &style);
        assert!(matches!(
            paint.last(),
            Some(CompletionPaint::Label { label, ghost: false, .. })
                if label.x == layout.gutter_px && label.cells.concat() == "\u{2026}"
        ));
    }

    #[test]
    fn popup_with_no_spare_rows_preserves_only_the_ghost_preview() {
        let (mut snap, layout, mut editor) = completion_fixture();
        snap.viewport_rows = 1;
        snap.input_caret = Some((0, 3));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = paint_snapshot_completion(&snap, &editor, &layout, &style);
        let [
            CompletionPaint::Label {
                label, ghost: true, ..
            },
        ] = paint.as_slice()
        else {
            panic!("expected only the ghost preview");
        };
        assert_eq!((label.x, label.y), (36.0, 24.0));
        assert_eq!(label.cells.concat(), "\u{2026}");

        editor.completion = None;
        assert!(paint_snapshot_completion(&snap, &editor, &layout, &style).is_empty());
    }
}

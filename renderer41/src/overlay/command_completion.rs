use commands41::CommandLineView;
use palette::Srgb;
use terminal41::TermSnapshot;
use unicode_width::UnicodeWidthStr;

use super::Label;
use crate::PreeditField;
use crate::PreeditState;
use crate::RecordingPopup;
use crate::card::CardPaint;
use crate::card::CardStyle;
use crate::card::card_item_paint;
use crate::card::card_paint;
use crate::layout::FrameLayout;
use crate::layout::command_completion_layout;
use crate::layout::command_completion_popup;
use crate::layout::truncate_command_label;

pub enum CompletionPaint {
    Rects(Vec<CardPaint>),
    Label {
        label: Label,
        background: Srgb<u8>,
        ghost: bool,
    },
}

pub fn command_editor_for_completion<'a>(
    editor: Option<&'a CommandLineView>,
    menu_open: bool,
    recording_popup: Option<&RecordingPopup>,
    preedit: Option<&PreeditState>,
) -> Option<&'a CommandLineView> {
    editor.filter(|_| {
        !menu_open
            && recording_popup.is_none()
            && !preedit.is_some_and(|state| {
                state.field == PreeditField::Terminal && !state.text.is_empty()
            })
    })
}

/// Paint operations in order: ghost text, popup card, then each candidate.
/// The order preserves how the software painter composites overlapping layers.
pub fn command_completion(
    snap: &TermSnapshot,
    editor: &CommandLineView,
    layout: &FrameLayout,
    style: &CardStyle,
) -> Vec<CompletionPaint> {
    let Some(completion) = command_completion_layout(snap, layout) else {
        return Vec::new();
    };
    let mut paint = Vec::new();
    if let Some(text) = editor.completion.as_deref() {
        paint.push(CompletionPaint::Label {
            label: Label::new(
                &truncate_command_label(text, completion.cols),
                completion.x,
                completion.y,
                Srgb::new(125, 136, 155),
            ),
            background: snap.palette.bg,
            ghost: true,
        });
    }
    let Some((list_y, visible_rows)) =
        command_completion_popup(&completion, editor.candidates.len(), snap, layout)
    else {
        return paint;
    };
    let first_index = editor
        .candidate_index
        .saturating_add(1)
        .saturating_sub(visible_rows)
        .min(editor.candidates.len() - visible_rows);
    let list_cells = editor
        .candidates
        .iter()
        .map(|candidate| candidate.as_str().width() + 2)
        .max()
        .unwrap_or(1)
        .min(snap.viewport_cols as usize)
        .max(1);
    let list_w = list_cells as f32 * layout.cell_w;
    let list_h = visible_rows as f32 * layout.cell_h;
    let list_x = completion
        .x
        .min(layout.gutter_px + snap.viewport_cols as f32 * layout.cell_w - list_w);
    let (top, bottom) = if list_y < completion.y {
        (layout.tab_bar_h, completion.y)
    } else {
        (
            completion.y + layout.cell_h,
            layout.tab_bar_h + snap.viewport_rows as f32 * layout.cell_h,
        )
    };
    let [top, bottom] = [top, bottom].map(|edge| (edge - 0.5).ceil());
    let mut card = card_paint((list_x, list_y, list_w, list_h), style);
    card.retain_mut(|span| {
        let (_, y, _, h) = span.rect;
        let clipped_y = y.max(top);
        let clipped_h = (y + h).min(bottom) - clipped_y;
        span.rect.1 = clipped_y;
        span.rect.3 = clipped_h;
        clipped_h > 0.0
    });
    paint.push(CompletionPaint::Rects(card));
    for (row, candidate) in editor.candidates[first_index..first_index + visible_rows]
        .iter()
        .enumerate()
    {
        let y = list_y + row as f32 * layout.cell_h;
        let color = if first_index + row == editor.candidate_index {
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
                &truncate_command_label(candidate, list_cells.saturating_sub(1)),
                list_x + layout.cell_w,
                y,
                color,
            ),
            background: style.surface,
            ghost: false,
        });
    }
    paint
}

#[cfg(test)]
mod tests {
    use commands41::CommandEditorCursorStyle;
    use terminal41::terminal_snapshot_buffer;
    use terminal41::test_support::TestTerm;

    use super::*;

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
        snap.cursor = Some((2, 1));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        for menu_open in [false, true, false] {
            let visible = command_editor_for_completion(Some(&editor), menu_open, None, None);
            let paint = visible
                .map(|editor| command_completion(&snap, editor, &layout, &style))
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
        snap.cursor = Some((2, 14));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let confirmation = RecordingPopup::new(vec![
            "Start recording this session?".into(),
            "Enter: start recording".into(),
        ]);
        let prompt = crate::overlay::recording_popup(&confirmation, &layout, &style, (332.0, 88.0));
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
        for active in [None, Some(&confirmation), None] {
            let paint = command_editor_for_completion(Some(&editor), false, active, None)
                .map(|editor| command_completion(&snap, editor, &layout, &style))
                .unwrap_or_default();
            if active.is_some() {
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
        snap.cursor = Some((3, 1));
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
            let paint = command_editor_for_completion(Some(&editor), false, None, preedit)
                .map(|editor| command_completion(&snap, editor, &layout, &style))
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
        snap.cursor = Some((3, 3));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = command_completion(&snap, &editor, &layout, &style);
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
        snap.cursor = Some((0, 3));
        editor.candidates = ["one", "two", "end"].map(String::from).into();
        editor.candidate_index = 2;
        let style = CardStyle::new(&snap.palette, layout.cell_h);

        for (block_offset, cursor_y, list_y) in [(0.0, 24.0, 40.0), (16.0, 40.0, 24.0)] {
            layout.block_y_offset = block_offset;
            let paint = command_completion(&snap, &editor, &layout, &style);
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
    fn popup_with_no_spare_rows_preserves_only_the_ghost_preview() {
        let (mut snap, layout, mut editor) = completion_fixture();
        snap.viewport_rows = 1;
        snap.cursor = Some((0, 3));
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let paint = command_completion(&snap, &editor, &layout, &style);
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
        assert!(command_completion(&snap, &editor, &layout, &style).is_empty());
    }
}

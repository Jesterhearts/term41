use palette::Srgb;
use terminal41::TermSnapshot;
use unicode_width::UnicodeWidthStr;

use super::Label;
use crate::card::CardPaint;
use crate::card::CardStyle;
use crate::card::card_item_paint;
use crate::card::card_paint;
use crate::layout::FrameLayout;
use crate::layout::command_completion_layout;
use crate::layout::command_completion_list_y;
use crate::layout::truncate_command_label;

pub enum CompletionPaint {
    Rects(Vec<CardPaint>),
    Label {
        label: Label,
        background: Srgb<u8>,
        ghost: bool,
    },
}

/// Paint operations in order: ghost text, popup card, then each candidate.
/// The order preserves how the software painter composites overlapping layers.
pub fn command_completion(
    snap: &TermSnapshot,
    editor: &commands41::CommandLineView,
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
    if editor.candidates.is_empty() {
        return paint;
    }

    let visible_rows = editor.candidates.len().min(snap.viewport_rows as usize);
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
    let list_y = command_completion_list_y(&completion, list_h, snap, layout);

    paint.push(CompletionPaint::Rects(card_paint(
        (list_x, list_y, list_w, list_h),
        style,
    )));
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
    use commands41::CommandLineView;
    use terminal41::terminal_snapshot_buffer;
    use terminal41::test_support::TestTerm;

    use super::*;

    #[test]
    fn narrow_popup_clips_wide_labels_and_opens_above_the_bottom_cursor() {
        let mut term = TestTerm::new(4, 4, 0, 16, 8);
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let mut snap = (**snapshots.read()).clone();
        snap.cursor = Some((3, 3));
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
        };
        let style = CardStyle::new(&snap.palette, layout.cell_h);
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

        snap.viewport_rows = 1;
        snap.cursor = Some((0, 3));
        let short_popup = command_completion(&snap, &editor, &layout, &style);
        let Some(CompletionPaint::Label { label, .. }) = short_popup.last() else {
            panic!("expected the selected candidate");
        };
        assert_eq!(label.cells.concat(), "ne\u{2026}");
        assert_eq!(label.color, style.text);
    }
}

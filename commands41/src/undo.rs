use std::sync::Arc;

use crate::EditorSelection;
use crate::TextBuffer;

const MAX_UNDO_STEPS: usize = 128;
const MAX_UNDO_BYTES: usize = 4 * 1024 * 1024;
const TYPING_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorSnapshot {
    buffer: Arc<String>,
    cursor: usize,
    selection: Option<EditorSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UndoPoint {
    Snapshot(EditorSnapshot),
    Replace {
        range: std::ops::Range<usize>,
        text: Arc<String>,
        cursor: usize,
        selection: Option<EditorSelection>,
    },
}

impl UndoPoint {
    fn bytes(&self) -> usize {
        match self {
            Self::Snapshot(snapshot) => snapshot.buffer.len(),
            Self::Replace { text, .. } => text.len(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UndoHistory {
    // Shell rollback snapshots share the stacks, and later checkpoints can copy
    // the stack entries without copying their text.
    undo: Arc<Vec<UndoPoint>>,
    redo: Arc<Vec<UndoPoint>>,
    typing: Option<(usize, std::time::Instant)>,
    before_large_edit: Option<EditorSnapshot>,
}

pub(crate) fn can_group_insert(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|ch| !ch.is_whitespace()) && chars.next().is_none()
}

pub(crate) fn end_typing_group(history: &mut UndoHistory) {
    history.typing = None;
}

pub(crate) fn begin_insert(
    history: &mut UndoHistory,
    buffer: &TextBuffer,
    text: &str,
) {
    let groupable =
        buffer.text.len() <= MAX_UNDO_BYTES && can_group_insert(text) && buffer.selection.is_none();
    let now = std::time::Instant::now();
    let continues = groupable
        && history.typing.is_some_and(|(cursor, last_key)| {
            cursor == buffer.cursor && now.duration_since(last_key) < TYPING_INTERVAL
        });
    if !continues {
        push_undo_snapshot(history, buffer);
    }
    history.typing = groupable.then_some((buffer.cursor + text.len(), now));
}

pub(crate) fn push_undo_snapshot(
    history: &mut UndoHistory,
    buffer: &TextBuffer,
) {
    end_typing_group(history);
    if !history.redo.is_empty() {
        history.redo = Arc::default();
    }
    if history.before_large_edit.is_some() {
        return;
    }
    let snapshot = editor_snapshot(buffer);
    if snapshot.buffer.len() > MAX_UNDO_BYTES {
        history.before_large_edit = Some(snapshot);
    } else {
        let point = UndoPoint::Snapshot(snapshot);
        if history.undo.last() != Some(&point) {
            push_point(Arc::make_mut(&mut history.undo), point);
        }
    }
}

pub(crate) fn finish_edit(
    history: &mut UndoHistory,
    buffer: &TextBuffer,
) {
    let Some(before) = history.before_large_edit.take() else {
        return;
    };
    let after = &buffer.text;
    let prefix = before
        .buffer
        .bytes()
        .zip(after.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let prefix = before.buffer.floor_char_boundary(prefix);
    let suffix = before.buffer[prefix..]
        .bytes()
        .rev()
        .zip(after[prefix..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let before_end = before
        .buffer
        .ceil_char_boundary(before.buffer.len() - suffix);
    let suffix = before.buffer.len() - before_end;
    let after_end = after.len() - suffix;
    if before_end - prefix > MAX_UNDO_BYTES {
        // Relative edits before this gap no longer apply. An older full
        // snapshot, such as the state before the paste, is still usable.
        let stack = Arc::make_mut(&mut history.undo);
        while matches!(stack.last(), Some(UndoPoint::Replace { .. })) {
            stack.pop();
        }
        return;
    }
    push_point(
        Arc::make_mut(&mut history.undo),
        UndoPoint::Replace {
            range: prefix..after_end,
            text: Arc::new(before.buffer[prefix..before_end].to_owned()),
            cursor: before.cursor,
            selection: before.selection,
        },
    );
}

fn editor_snapshot(buffer: &TextBuffer) -> EditorSnapshot {
    EditorSnapshot {
        buffer: Arc::new(buffer.text.clone()),
        cursor: buffer.cursor,
        selection: buffer.selection,
    }
}

fn push_point(
    stack: &mut Vec<UndoPoint>,
    point: UndoPoint,
) {
    if point.bytes() > MAX_UNDO_BYTES {
        stack.clear();
        return;
    }
    stack.push(point);
    let mut bytes = 0usize;
    let keep = stack
        .iter()
        .rev()
        .take(MAX_UNDO_STEPS)
        .take_while(|snapshot| {
            bytes = bytes.saturating_add(snapshot.bytes());
            bytes <= MAX_UNDO_BYTES
        })
        .count();
    stack.drain(..stack.len() - keep);
}

pub(crate) fn undo_text_edit(
    history: &mut UndoHistory,
    buffer: &mut TextBuffer,
) -> bool {
    restore_point(&mut history.undo, &mut history.redo, buffer)
}

pub(crate) fn redo_text_edit(
    history: &mut UndoHistory,
    buffer: &mut TextBuffer,
) -> bool {
    restore_point(&mut history.redo, &mut history.undo, buffer)
}

fn restore_point(
    from: &mut Arc<Vec<UndoPoint>>,
    to: &mut Arc<Vec<UndoPoint>>,
    buffer: &mut TextBuffer,
) -> bool {
    if from.is_empty() {
        return false;
    }
    let point = Arc::make_mut(from).pop().expect("undo stack is not empty");
    let inverse = apply_point(buffer, point);
    push_point(Arc::make_mut(to), inverse);
    true
}

fn apply_point(
    buffer: &mut TextBuffer,
    point: UndoPoint,
) -> UndoPoint {
    match point {
        UndoPoint::Snapshot(snapshot) => UndoPoint::Snapshot(EditorSnapshot {
            buffer: Arc::new(std::mem::replace(
                &mut buffer.text,
                Arc::unwrap_or_clone(snapshot.buffer),
            )),
            cursor: std::mem::replace(&mut buffer.cursor, snapshot.cursor),
            selection: std::mem::replace(&mut buffer.selection, snapshot.selection),
        }),
        UndoPoint::Replace {
            range,
            text,
            cursor,
            selection,
        } => {
            let inverse = UndoPoint::Replace {
                range: range.start..range.start + text.len(),
                text: Arc::new(buffer.text[range.clone()].to_owned()),
                cursor: std::mem::replace(&mut buffer.cursor, cursor),
                selection: std::mem::replace(&mut buffer.selection, selection),
            };
            buffer.text.replace_range(range, &text);
            inverse
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandEditor;
    use crate::EditOutcome;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::TextBuffer;
    use crate::VimKey;
    use crate::editing;

    #[test]
    fn unavailable_undo_or_redo_cancels_a_pending_vim_operator() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        for action in [EditorInput::Redo, EditorInput::Undo] {
            let mut editor = CommandEditor {
                line: TextBuffer {
                    text: "one two".into(),
                    ..TextBuffer::default()
                },
                ..CommandEditor::default()
            };
            editing::apply_input(
                &mut editor,
                EditorInput::Vim(VimKey::Text("d".into())),
                &settings,
            );
            assert_eq!(
                editing::apply_input(&mut editor, action, &settings),
                EditOutcome::Ignored
            );
            assert_eq!(
                editing::apply_input(
                    &mut editor,
                    EditorInput::Vim(VimKey::Text("w".into())),
                    &settings,
                ),
                EditOutcome::Updated
            );
            assert_eq!(editor.view(&settings).text, "one two");
            assert_eq!(editor.view(&settings).cursor, 4);
        }
    }

    #[test]
    fn undo_and_redo_restore_insertion_cursor_after_disabling_vim() {
        let settings = EditorSettings::default();
        let vim = EditorSettings {
            vim_mode: true,
            ..settings.clone()
        };
        let mut editor = CommandEditor::new();
        editing::apply_input(&mut editor, EditorInput::Paste("abc".into()), &vim);

        editing::apply_input(&mut editor, EditorInput::MoveEnd, &settings);
        editing::apply_input(&mut editor, EditorInput::Insert(" ".into()), &settings);

        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "abc");
        assert_eq!(editor.view(&settings).cursor, 3);
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Redo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "abc ");
        assert_eq!(editor.view(&settings).cursor, 4);
    }

    #[test]
    fn refreshed_editor_snapshots_share_undo_without_changing_rollback() {
        let settings = EditorSettings::default();
        let mut editor = CommandEditor::new();
        editing::apply_input(
            &mut editor,
            EditorInput::Insert("a".repeat(256 * 1024)),
            &settings,
        );
        editing::apply_input(&mut editor, EditorInput::Insert("bc".into()), &settings);
        let confirmed = editor.clone();
        for _ in 0..3 {
            editor.displayed_view(&settings);
            assert!(Arc::ptr_eq(&confirmed.undo.undo, &editor.clone().undo.undo));
        }
        editing::apply_input(&mut editor, EditorInput::Paste("de".into()), &settings);
        let snapshot_buffer = |point: &UndoPoint| match point {
            UndoPoint::Snapshot(snapshot) => snapshot.buffer.as_ptr(),
            _ => panic!("expected a full undo snapshot"),
        };
        assert_eq!(
            snapshot_buffer(&confirmed.undo.undo[1]),
            snapshot_buffer(&editor.undo.undo[1])
        );
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.line.text, confirmed.line.text);
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.line.text.len(), 256 * 1024);
        assert!(confirmed.line.text.ends_with("bc"));
        let mut restored = confirmed.clone();
        assert_eq!(
            editing::apply_input(&mut restored, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(restored.line.text, editor.line.text);
        assert_eq!(
            editing::apply_input(&mut restored, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert!(restored.line.text.is_empty());
    }

    #[test]
    fn checkpoints_share_large_relative_undo_payloads() {
        let prefix = "a".repeat(MAX_UNDO_BYTES + 1);
        let removed = "b".repeat(256 * 1024);
        let original = format!("{prefix}{removed}");
        let mut editor = CommandEditor {
            line: TextBuffer {
                text: original.clone(),
                cursor: original.len(),
                selection: Some(EditorSelection {
                    anchor: prefix.len(),
                    head: original.len(),
                }),
            },
            ..CommandEditor::default()
        };
        let settings = EditorSettings::default();
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Delete, &settings),
            EditOutcome::Updated
        );
        let confirmed = editor.clone();
        editing::apply_input(&mut editor, EditorInput::Paste("!".into()), &settings);
        let replacement_text = |point: &UndoPoint| match point {
            UndoPoint::Replace { text, .. } => text.as_ptr(),
            _ => panic!("expected a relative undo point"),
        };
        assert_eq!(
            replacement_text(&confirmed.undo.undo[0]),
            replacement_text(&editor.undo.undo[0])
        );
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.line.text, prefix);
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.line.text, original);
        assert_eq!(
            editing::apply_input(&mut editor, EditorInput::Redo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.line.text, confirmed.line.text);
    }
}

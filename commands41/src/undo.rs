use std::sync::Arc;

use crate::CommandEditor;
use crate::EditOutcome;
use crate::EditorSelection;
use crate::completion;
use crate::editing;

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

pub(crate) fn end_typing_group(editor: &mut CommandEditor) {
    editor.undo.typing = None;
}

pub(crate) fn begin_insert(
    editor: &mut CommandEditor,
    text: &str,
) {
    let groupable = editor.buffer.len() <= MAX_UNDO_BYTES
        && can_group_insert(text)
        && editor.selection.is_none();
    let now = std::time::Instant::now();
    let continues = groupable
        && editor.undo.typing.is_some_and(|(cursor, last_key)| {
            cursor == editor.cursor && now.duration_since(last_key) < TYPING_INTERVAL
        });
    if !continues {
        push_undo_snapshot(editor);
    }
    editor.undo.typing = groupable.then_some((editor.cursor + text.len(), now));
}

pub(crate) fn push_undo_snapshot(editor: &mut CommandEditor) {
    end_typing_group(editor);
    if !editor.undo.redo.is_empty() {
        editor.undo.redo = Arc::default();
    }
    if editor.undo.before_large_edit.is_some() {
        return;
    }
    let snapshot = editor_snapshot(editor);
    if snapshot.buffer.len() > MAX_UNDO_BYTES {
        editor.undo.before_large_edit = Some(snapshot);
    } else {
        let point = UndoPoint::Snapshot(snapshot);
        if editor.undo.undo.last() != Some(&point) {
            push_point(Arc::make_mut(&mut editor.undo.undo), point);
        }
    }
}

pub(crate) fn finish_edit(editor: &mut CommandEditor) {
    let Some(before) = editor.undo.before_large_edit.take() else {
        return;
    };
    let after = &editor.buffer;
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
        let stack = Arc::make_mut(&mut editor.undo.undo);
        while matches!(stack.last(), Some(UndoPoint::Replace { .. })) {
            stack.pop();
        }
        return;
    }
    push_point(
        Arc::make_mut(&mut editor.undo.undo),
        UndoPoint::Replace {
            range: prefix..after_end,
            text: Arc::new(before.buffer[prefix..before_end].to_owned()),
            cursor: before.cursor,
            selection: before.selection,
        },
    );
}

fn editor_snapshot(editor: &CommandEditor) -> EditorSnapshot {
    EditorSnapshot {
        buffer: Arc::new(editor.buffer.clone()),
        cursor: editor.cursor,
        selection: editor.selection,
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
    editor: &mut CommandEditor,
    vim_mode: bool,
) -> EditOutcome {
    editor.vim_pending = None;
    let Some(point) = Arc::make_mut(&mut editor.undo.undo).pop() else {
        return EditOutcome::Ignored;
    };
    let inverse = apply_point(editor, point, vim_mode);
    push_point(Arc::make_mut(&mut editor.undo.redo), inverse);
    EditOutcome::Updated
}

pub(crate) fn redo_text_edit(
    editor: &mut CommandEditor,
    vim_mode: bool,
) -> EditOutcome {
    editor.vim_pending = None;
    let Some(point) = Arc::make_mut(&mut editor.undo.redo).pop() else {
        return EditOutcome::Ignored;
    };
    let inverse = apply_point(editor, point, vim_mode);
    push_point(Arc::make_mut(&mut editor.undo.undo), inverse);
    EditOutcome::Updated
}

fn apply_point(
    editor: &mut CommandEditor,
    point: UndoPoint,
    vim_mode: bool,
) -> UndoPoint {
    completion::clear_completion_state(editor);
    let inverse = match point {
        UndoPoint::Snapshot(snapshot) => UndoPoint::Snapshot(EditorSnapshot {
            buffer: Arc::new(std::mem::replace(
                &mut editor.buffer,
                Arc::unwrap_or_clone(snapshot.buffer),
            )),
            cursor: std::mem::replace(&mut editor.cursor, snapshot.cursor),
            selection: std::mem::replace(&mut editor.selection, snapshot.selection),
        }),
        UndoPoint::Replace {
            range,
            text,
            cursor,
            selection,
        } => {
            let inverse = UndoPoint::Replace {
                range: range.start..range.start + text.len(),
                text: Arc::new(editor.buffer[range.clone()].to_owned()),
                cursor: std::mem::replace(&mut editor.cursor, cursor),
                selection: std::mem::replace(&mut editor.selection, selection),
            };
            editor.buffer.replace_range(range, &text);
            inverse
        }
    };
    editing::replace_history_edit_with_draft(editor);
    if vim_mode && !editor.is_vim_insert_mode() {
        crate::vim::normalize_vim_normal_cursor(editor);
    }
    inverse
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::VimKey;

    #[test]
    fn unavailable_undo_or_redo_cancels_a_pending_vim_operator() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        for action in [EditorInput::Redo, EditorInput::Undo] {
            let mut editor = CommandEditor {
                buffer: "one two".into(),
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
        assert_eq!(undo_text_edit(&mut editor, false), EditOutcome::Updated);
        assert_eq!(editor.buffer, confirmed.buffer);
        assert_eq!(undo_text_edit(&mut editor, false), EditOutcome::Updated);
        assert_eq!(editor.buffer.len(), 256 * 1024);
        assert!(confirmed.buffer.ends_with("bc"));
        let mut restored = confirmed.clone();
        assert_eq!(undo_text_edit(&mut restored, false), EditOutcome::Updated);
        assert_eq!(restored.buffer, editor.buffer);
        assert_eq!(undo_text_edit(&mut restored, false), EditOutcome::Updated);
        assert!(restored.buffer.is_empty());
    }

    #[test]
    fn checkpoints_share_large_relative_undo_payloads() {
        let prefix = "a".repeat(MAX_UNDO_BYTES + 1);
        let removed = "b".repeat(256 * 1024);
        let original = format!("{prefix}{removed}");
        let mut editor = CommandEditor {
            buffer: original.clone(),
            cursor: original.len(),
            selection: Some(EditorSelection {
                anchor: prefix.len(),
                head: original.len(),
            }),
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
        assert_eq!(undo_text_edit(&mut editor, false), EditOutcome::Updated);
        assert_eq!(editor.buffer, prefix);
        assert_eq!(undo_text_edit(&mut editor, false), EditOutcome::Updated);
        assert_eq!(editor.buffer, original);
        assert_eq!(redo_text_edit(&mut editor, false), EditOutcome::Updated);
        assert_eq!(editor.buffer, confirmed.buffer);
    }
}

use std::ops::Range;

use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

use crate::CommandEditor;
use crate::EditOutcome;
use crate::EditorInput;
use crate::EditorSelection;
use crate::EditorSettings;
use crate::completion;
use crate::completion::CompletionDirection;
use crate::history;
use crate::syntax::is_operator_char;
use crate::undo;
use crate::vim::current_line_range;

pub fn set_cursor(
    editor: &mut CommandEditor,
    cursor: usize,
) -> EditOutcome {
    let Some(cursor) = valid_boundary(&editor.buffer, cursor) else {
        return EditOutcome::Ignored;
    };
    completion::clear_completion_state(editor);
    editor.cursor = cursor;
    clear_selection(editor);
    EditOutcome::Updated
}

pub fn select_range(
    editor: &mut CommandEditor,
    anchor: usize,
    head: usize,
) -> EditOutcome {
    let (Some(anchor), Some(head)) = (
        valid_boundary(&editor.buffer, anchor),
        valid_boundary(&editor.buffer, head),
    ) else {
        return EditOutcome::Ignored;
    };
    completion::clear_completion_state(editor);
    editor.cursor = head;
    editor.selection = Some(EditorSelection { anchor, head });
    editor.selection_revision = editor.selection_revision.wrapping_add(1);
    EditOutcome::Updated
}

pub fn selected_text(editor: &CommandEditor) -> Option<String> {
    Some(editor.buffer[selection_range(editor)?].to_owned())
}

pub fn clear_selection(editor: &mut CommandEditor) -> EditOutcome {
    if editor.selection.take().is_some() {
        editor.selection_revision = editor.selection_revision.wrapping_add(1);
        EditOutcome::Updated
    } else {
        EditOutcome::Ignored
    }
}

pub fn apply_input(
    editor: &mut CommandEditor,
    input: EditorInput,
    settings: &EditorSettings,
) -> EditOutcome {
    let before = editor.selection;
    let outcome = apply_editor_input(editor, input, settings);
    if outcome == EditOutcome::Updated {
        editor.cursor = boundary_at_or_after(&editor.buffer, editor.cursor);
        if let Some(selection) = &mut editor.selection {
            selection.anchor = boundary_at_or_after(&editor.buffer, selection.anchor);
            selection.head = boundary_at_or_after(&editor.buffer, selection.head);
        }
    }
    undo::finish_edit(editor);
    if editor.selection != before {
        editor.selection_revision = editor.selection_revision.wrapping_add(1);
    }
    outcome
}

fn apply_editor_input(
    editor: &mut CommandEditor,
    input: EditorInput,
    settings: &EditorSettings,
) -> EditOutcome {
    completion::sync_completion_sources(editor, settings);
    if !matches!(&input, EditorInput::Insert(text) if undo::can_group_insert(text))
        && !matches!(&input, EditorInput::Vim(crate::VimKey::Text(_)))
    {
        undo::end_typing_group(editor);
    }
    let paste = matches!(input, EditorInput::Paste(_));
    match input {
        EditorInput::Insert(text) | EditorInput::Paste(text) => {
            if text.is_empty() {
                return EditOutcome::Ignored;
            }
            editor.vim_pending = None;
            if paste {
                undo::push_undo_snapshot(editor);
            } else {
                undo::begin_insert(editor, &text);
            }
            completion::clear_completion_state(editor);
            replace_history_edit_with_draft(editor);
            replace_selection_or_insert(editor, &text);
            if settings.vim_mode && !editor.is_vim_insert_mode() {
                crate::vim::place_vim_cursor_on_inserted_text(editor);
            }
            EditOutcome::Updated
        }
        EditorInput::Vim(key) => crate::vim::apply_vim_key(editor, key, settings),
        EditorInput::Enter => submit(editor, settings),
        EditorInput::Backspace => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(prev) = previous_grapheme_boundary(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            replace_text(editor, prev..editor.cursor, "");
            EditOutcome::Updated
        }
        EditorInput::Delete => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(next) = next_grapheme_boundary(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            replace_text(editor, editor.cursor..next, "");
            EditOutcome::Updated
        }
        EditorInput::MoveLeft => {
            let Some(prev) = previous_grapheme_boundary(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            completion::clear_completion_state(editor);
            editor.cursor = prev;
            editor.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveRight => {
            if completion::accept_selected_completion(editor)
                || completion::accept_path_cycle(editor)
                || completion::accept_displayed_completion(editor, settings)
            {
                return EditOutcome::Updated;
            }
            let Some(next) = next_grapheme_boundary(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            completion::clear_completion_state(editor);
            editor.cursor = next;
            editor.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveWordLeft => {
            let Some(prev) = previous_word_start(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            completion::clear_completion_state(editor);
            editor.cursor = prev;
            editor.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveWordRight => {
            let Some(next) = next_word_end(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            completion::clear_completion_state(editor);
            editor.cursor = next;
            editor.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveHome | EditorInput::MoveLineStart => {
            let start = if input == EditorInput::MoveHome {
                0
            } else {
                current_line_range(&editor.buffer, editor.cursor).0
            };
            if editor.cursor == start {
                EditOutcome::Ignored
            } else {
                completion::clear_completion_state(editor);
                editor.cursor = start;
                editor.selection = None;
                EditOutcome::Updated
            }
        }
        EditorInput::MoveEnd | EditorInput::MoveLineEnd => {
            let end = if input == EditorInput::MoveEnd {
                editor.buffer.len()
            } else {
                current_line_range(&editor.buffer, editor.cursor).1
            };
            if editor.cursor == end {
                EditOutcome::Ignored
            } else {
                completion::clear_completion_state(editor);
                editor.cursor = end;
                editor.selection = None;
                EditOutcome::Updated
            }
        }
        EditorInput::DeleteWordLeft => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(prev) = previous_word_start(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            editor.kill_buffer = editor.buffer[prev..editor.cursor].to_owned();
            replace_text(editor, prev..editor.cursor, "");
            EditOutcome::Updated
        }
        EditorInput::DeleteWordRight => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(next) = next_word_end(&editor.buffer, editor.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            editor.kill_buffer = editor.buffer[editor.cursor..next].to_owned();
            replace_text(editor, editor.cursor..next, "");
            EditOutcome::Updated
        }
        EditorInput::KillToStart => {
            let (start, _) = current_line_range(&editor.buffer, editor.cursor);
            if editor.cursor == start {
                return EditOutcome::Ignored;
            }
            begin_text_edit(editor);
            editor.kill_buffer = editor.buffer[start..editor.cursor].to_owned();
            editor.buffer.drain(start..editor.cursor);
            editor.cursor = start;
            editor.selection = None;
            EditOutcome::Updated
        }
        EditorInput::KillToEnd => {
            let (_, end) = current_line_range(&editor.buffer, editor.cursor);
            if editor.cursor == end {
                return EditOutcome::Ignored;
            }
            begin_text_edit(editor);
            editor.kill_buffer = editor.buffer[editor.cursor..end].to_owned();
            editor.buffer.drain(editor.cursor..end);
            editor.selection = None;
            EditOutcome::Updated
        }
        EditorInput::Yank => {
            if editor.kill_buffer.is_empty() {
                return EditOutcome::Ignored;
            }
            begin_text_edit(editor);
            let text = editor.kill_buffer.clone();
            replace_selection_or_insert(editor, &text);
            EditOutcome::Updated
        }
        EditorInput::Undo => undo::undo_text_edit(editor, settings.vim_mode),
        EditorInput::Redo => undo::redo_text_edit(editor, settings.vim_mode),
        EditorInput::HistoryPrevious => {
            if let Some(outcome) = completion::cycle_completion_selection(
                editor,
                settings,
                CompletionDirection::Previous,
            ) {
                return outcome;
            }
            if history::is_navigating(&editor.history) {
                return history_previous(editor, settings);
            }
            move_cursor_line(editor, LineDirection::Previous)
                .unwrap_or_else(|| history_previous(editor, settings))
        }
        EditorInput::HistoryNext => {
            if let Some(outcome) =
                completion::cycle_completion_selection(editor, settings, CompletionDirection::Next)
            {
                return outcome;
            }
            if history::is_navigating(&editor.history) {
                return history_next(editor, settings);
            }
            move_cursor_line(editor, LineDirection::Next)
                .unwrap_or_else(|| history_next(editor, settings))
        }
        EditorInput::Complete => completion::complete_current_prefix(editor, settings),
        EditorInput::Cancel => {
            if editor.buffer.is_empty() {
                EditOutcome::Ignored
            } else {
                editor.clear();
                EditOutcome::Canceled
            }
        }
    }
}

pub(crate) fn previous_grapheme_boundary(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    GraphemeCursor::new(cursor, text.len(), true)
        .prev_boundary(text, 0)
        .expect("the editor cursor is a character boundary in the full buffer")
}

pub(crate) fn next_grapheme_boundary(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    GraphemeCursor::new(cursor, text.len(), true)
        .next_boundary(text, 0)
        .expect("the editor cursor is a character boundary in the full buffer")
}

fn previous_word_start(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    if cursor == 0 || cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }

    let mut graphemes = text[..cursor].grapheme_indices(true).rev().peekable();
    while graphemes
        .next_if(|(_, text)| is_word_separator(text))
        .is_some()
    {}
    let boundary = graphemes
        .take_while(|(_, text)| !is_word_separator(text))
        .map(|(index, _)| index)
        .last()
        .unwrap_or(0);
    Some(boundary)
}

fn next_word_end(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    if cursor >= text.len() || !text.is_char_boundary(cursor) {
        return None;
    }

    let mut graphemes = text[cursor..].grapheme_indices(true).peekable();
    while graphemes
        .next_if(|(_, text)| is_word_separator(text))
        .is_some()
    {}
    let boundary = graphemes
        .take_while(|(_, text)| !is_word_separator(text))
        .map(|(index, grapheme)| cursor + index + grapheme.len())
        .last()
        .unwrap_or(text.len());
    Some(boundary)
}

fn is_word_separator(grapheme: &str) -> bool {
    grapheme
        .chars()
        .next()
        .is_some_and(|ch| ch.is_whitespace() || is_operator_char(ch))
}

pub(crate) fn replace_history_edit_with_draft(editor: &mut CommandEditor) {
    history::clear(&mut editor.history);
}

pub(crate) fn begin_text_edit(editor: &mut CommandEditor) {
    undo::push_undo_snapshot(editor);
    completion::clear_completion_state(editor);
    replace_history_edit_with_draft(editor);
}

fn valid_boundary(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    (cursor <= text.len() && text.is_char_boundary(cursor))
        .then(|| boundary_at_or_after(text, cursor))
}

fn boundary_at_or_after(
    text: &str,
    cursor: usize,
) -> usize {
    let mut grapheme = GraphemeCursor::new(cursor, text.len(), true);
    if grapheme
        .is_boundary(text, 0)
        .expect("the full buffer supplies grapheme context")
    {
        cursor
    } else {
        grapheme
            .next_boundary(text, 0)
            .expect("the full buffer supplies grapheme context")
            .unwrap_or(text.len())
    }
}

pub(crate) fn replace_selection_or_insert(
    editor: &mut CommandEditor,
    text: &str,
) {
    let range = selection_range(editor).unwrap_or(editor.cursor..editor.cursor);
    replace_text(editor, range, text);
}

fn selection_range(editor: &CommandEditor) -> Option<Range<usize>> {
    let selection = editor.selection?;
    if selection.is_empty() {
        return None;
    }
    let (start, end) = selection.ordered();
    Some(start..end)
}

fn delete_selection(editor: &mut CommandEditor) -> bool {
    let Some(range) = selection_range(editor) else {
        return false;
    };
    begin_text_edit(editor);
    replace_text(editor, range, "");
    true
}

fn replace_text(
    editor: &mut CommandEditor,
    range: Range<usize>,
    text: &str,
) {
    let cursor = range.start + text.len();
    editor.buffer.replace_range(range, text);
    editor.cursor = cursor;
    editor.selection = None;
}

fn history_previous(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> EditOutcome {
    let navigation = history::previous(
        &mut editor.history,
        &editor.buffer,
        &settings.history_entries,
        settings.max_history,
        settings.allow_multiline_history,
    );
    apply_history_navigation(editor, navigation)
}

fn history_next(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> EditOutcome {
    let navigation = history::next(
        &mut editor.history,
        &editor.buffer,
        &settings.history_entries,
        settings.max_history,
        settings.allow_multiline_history,
    );
    apply_history_navigation(editor, navigation)
}

fn apply_history_navigation(
    editor: &mut CommandEditor,
    navigation: Option<history::HistoryNavigation>,
) -> EditOutcome {
    let Some(navigation) = navigation else {
        return EditOutcome::Ignored;
    };
    completion::clear_completion_state(editor);
    match navigation {
        history::HistoryNavigation::Command(command) => {
            undo::end_typing_group(editor);
            if editor.history.draft.is_none() {
                editor.history.draft = Some(history::Draft {
                    buffer: std::mem::take(&mut editor.buffer),
                    cursor: editor.cursor,
                    selection: editor.selection,
                    undo: std::mem::take(&mut editor.undo),
                });
            }
            editor.undo = undo::UndoHistory::default();
            editor.buffer = command;
            editor.cursor = editor.buffer.len();
            editor.selection = None;
        }
        history::HistoryNavigation::Draft(draft) => {
            editor.buffer = draft.buffer;
            editor.cursor = draft.cursor;
            editor.selection = draft.selection;
            editor.undo = draft.undo;
        }
    }
    EditOutcome::Updated
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineDirection {
    Previous,
    Next,
}

fn move_cursor_line(
    editor: &mut CommandEditor,
    direction: LineDirection,
) -> Option<EditOutcome> {
    let target = adjacent_line_target(&editor.buffer, editor.cursor, direction)?;
    completion::clear_completion_state(editor);
    editor.cursor = target;
    editor.selection = None;
    Some(EditOutcome::Updated)
}

/// Keep the cursor's grapheme column on the adjacent line, clamping to its end.
/// Returns no target at the first or last line when moving past the buffer.
pub(crate) fn adjacent_line_target(
    text: &str,
    cursor: usize,
    direction: LineDirection,
) -> Option<usize> {
    let lines = line_ranges(text);
    let current = line_index_at_cursor(&lines, cursor);
    let target = match direction {
        LineDirection::Previous => current.checked_sub(1)?,
        LineDirection::Next => current + 1,
    };
    let &(target_start, target_end) = lines.get(target)?;
    let column = text[lines[current].0..cursor].graphemes(true).count();
    let target_cursor = text[target_start..target_end]
        .grapheme_indices(true)
        .nth(column)
        .map_or(target_end, |(offset, _)| target_start + offset);
    Some(target_cursor)
}

pub(crate) fn line_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            ranges.push((start, idx));
            start = idx + ch.len_utf8();
        }
    }
    ranges.push((start, text.len()));
    ranges
}

pub(crate) fn line_index_at_cursor(
    lines: &[(usize, usize)],
    cursor: usize,
) -> usize {
    for (idx, &(_, end)) in lines.iter().enumerate() {
        if cursor <= end {
            return idx;
        }
    }
    lines.len().saturating_sub(1)
}

fn submit(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> EditOutcome {
    let command = editor.take_submission();
    editor.record_submission(&command, settings.max_history);
    EditOutcome::Submitted(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HistoryEntry;

    #[test]
    fn horizontal_movement_keeps_combining_text_and_emoji_together() {
        let settings = EditorSettings::default();
        let mut editor = CommandEditor::new();
        let graphemes = [
            "x",
            "e\u{301}",
            "\u{1f469}\u{200d}\u{1f4bb}",
            "\u{1f1e8}\u{1f1e6}",
            "\u{1f1fa}\u{1f1f8}",
            "y",
        ];
        apply_input(
            &mut editor,
            EditorInput::Paste(graphemes.concat()),
            &settings,
        );

        let mut cursor = editor.buffer.len();
        for grapheme in graphemes.iter().rev() {
            cursor -= grapheme.len();
            assert_eq!(
                apply_input(&mut editor, EditorInput::MoveLeft, &settings),
                EditOutcome::Updated,
            );
            assert_eq!(editor.cursor, cursor);
        }
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveLeft, &settings),
            EditOutcome::Ignored,
        );
        for grapheme in graphemes {
            cursor += grapheme.len();
            assert_eq!(
                apply_input(&mut editor, EditorInput::MoveRight, &settings),
                EditOutcome::Updated,
            );
            assert_eq!(editor.cursor, cursor);
        }
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Ignored,
        );
    }

    #[test]
    fn submit_preserves_the_shell_buffer() {
        let settings = EditorSettings::default();
        let backtick_settings = EditorSettings {
            escape_character: '`',
            ..settings.clone()
        };
        for (command, settings) in [
            ("cargo\n test\n\n--workspace  ", &settings),
            ("cargo \\\ntest \\\n--workspace", &settings),
            ("cargo `\ntest", &backtick_settings),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert(command.to_owned()),
                settings,
            );

            assert_eq!(
                apply_input(&mut editor, EditorInput::Enter, settings),
                EditOutcome::Submitted(command.to_owned())
            );
        }
    }

    #[test]
    fn history_arrows_move_by_grapheme_column_and_clear_selection() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        let text = "xyzw\ne\u{301}ab\nx";
        apply_input(&mut editor, EditorInput::Insert(text.to_owned()), &settings);
        assert_eq!(select_range(&mut editor, 0, 2), EditOutcome::Updated);

        for (input, before_cursor) in [
            (EditorInput::HistoryNext, "xyzw\ne\u{301}a"),
            (EditorInput::HistoryPrevious, "xy"),
            (EditorInput::HistoryNext, "xyzw\ne\u{301}a"),
            (EditorInput::HistoryNext, "xyzw\ne\u{301}ab\nx"),
            (EditorInput::HistoryPrevious, "xyzw\ne\u{301}"),
        ] {
            assert_eq!(
                apply_input(&mut editor, input, &settings),
                EditOutcome::Updated
            );
            let view = editor.view(&settings);
            assert_eq!(view.text, text);
            assert_eq!(view.cursor, before_cursor.len());
            assert_eq!(editor.selection(), None);
        }
    }

    #[test]
    fn multiline_vertical_movement_falls_back_to_history_at_edges() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("history".to_owned()),
            &settings,
        );
        apply_input(&mut editor, EditorInput::Enter, &settings);
        apply_input(
            &mut editor,
            EditorInput::Insert("one\ntwo".to_owned()),
            &settings,
        );
        apply_input(&mut editor, EditorInput::MoveHome, &settings);

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "history");
    }

    #[test]
    fn history_arrows_keep_navigating_when_selected_entry_has_completions() {
        let (mut editor, settings) = editor_at_completable_history_entry();

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo clippy");
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryNext, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo");
    }

    #[test]
    fn recalled_line_can_select_a_fuzzy_completion_or_continue_through_history() {
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo build"),
                HistoryEntry::external("cgb"),
            ]
            .into(),
            ..EditorSettings::default()
        };
        for (arrow, accept, next_history) in [
            (
                EditorInput::HistoryPrevious,
                EditorInput::Complete,
                "cargo build",
            ),
            (EditorInput::HistoryNext, EditorInput::MoveRight, ""),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
            let recalled = editor.displayed_view(&settings);
            assert_eq!(recalled.text, "cgb");
            assert_eq!(recalled.candidates, ["cargo build"]);
            assert_eq!(recalled.completion, None);
            assert_eq!(
                apply_input(&mut editor, EditorInput::Complete, &settings),
                EditOutcome::Ignored
            );
            assert_eq!(editor.displayed_view(&settings).text, "cgb");

            apply_input(&mut editor, arrow.clone(), &settings);
            assert_eq!(editor.displayed_view(&settings).text, "cgb");
            let mut continuing = editor.clone();
            apply_input(&mut continuing, arrow, &settings);
            assert_eq!(continuing.displayed_view(&settings).text, next_history);

            apply_input(&mut editor, accept, &settings);
            assert_eq!(editor.displayed_view(&settings).text, "cargo build");
        }
    }

    #[test]
    fn tab_completion_accepts_history_navigation_before_editing() {
        let (mut editor, settings) = editor_at_completable_history_entry();

        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo clippy");
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo");
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryNext, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cargo clippy");
    }

    fn editor_at_completable_history_entry() -> (CommandEditor, EditorSettings) {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo check"),
                HistoryEntry::external("cargo clippy"),
                HistoryEntry::external("cargo"),
            ]
            .into(),
            ..EditorSettings::default()
        };

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "cargo");
        assert!(!view.candidates.is_empty());
        (editor, settings)
    }

    #[test]
    fn tab_accepts_one_word_from_selected_history_completion() {
        let (mut editor, settings) = editor_with_selected_history_completion();

        apply_input(&mut editor, EditorInput::Complete, &settings);

        let view = editor.view(&settings);
        assert_eq!(view.text, "cargo clippy");
        assert_eq!(view.completion.as_deref(), Some(" --all"));
    }

    #[test]
    fn right_arrow_accepts_full_selected_history_completion() {
        let (mut editor, settings) = editor_with_selected_history_completion();

        apply_input(&mut editor, EditorInput::MoveRight, &settings);

        let view = editor.view(&settings);
        assert_eq!(view.text, "cargo clippy --all");
        assert!(view.completion.is_none());
    }

    fn editor_with_selected_history_completion() -> (CommandEditor, EditorSettings) {
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo clippy --all"),
                HistoryEntry::external("cargo check --workspace"),
            ]
            .into(),
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cargo".to_owned()),
            &settings,
        );
        apply_input(&mut editor, EditorInput::HistoryNext, &settings);
        (editor, settings)
    }

    #[test]
    fn backspace_deletes_before_empty_selection() {
        assert_deletes_before_empty_selection(EditorInput::Backspace, "a", 1);
    }

    #[test]
    fn delete_word_left_deletes_before_empty_selection() {
        assert_deletes_before_empty_selection(EditorInput::DeleteWordLeft, "", 0);
    }

    fn assert_deletes_before_empty_selection(
        input: EditorInput,
        text: &str,
        cursor: usize,
    ) {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(&mut editor, EditorInput::Insert("ab".to_owned()), &settings);
        assert_eq!(select_range(&mut editor, 2, 2), EditOutcome::Updated);
        let selection = editor.selection();
        let revision = editor.selection_revision();

        assert_eq!(
            apply_input(&mut editor, input, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, text);
        assert_eq!(view.cursor, cursor);
        assert_eq!(editor.selection(), None);
        assert_eq!(editor.selection_revision(), revision.wrapping_add(1));

        assert_eq!(
            apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "ab");
        assert_eq!(view.cursor, 2);
        assert_eq!(editor.selection(), selection);
    }
}

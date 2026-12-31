use std::ops::Range;

use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

use crate::CommandEditor;
use crate::EditOutcome;
use crate::EditorInput;
use crate::EditorSelection;
use crate::EditorSettings;
use crate::completion;
use crate::completion::CompletionAction;
use crate::completion::CompletionDirection;
use crate::completion::CompletionEdit;
use crate::history;
use crate::shell_lexer::is_operator_char;
use crate::undo;

pub fn set_cursor(
    editor: &mut CommandEditor,
    cursor: usize,
) -> EditOutcome {
    let Some(cursor) = valid_boundary(&editor.line.text, cursor) else {
        return EditOutcome::Ignored;
    };
    editor.completion.clear();
    editor.line.cursor = cursor;
    clear_selection(editor);
    EditOutcome::Updated
}

pub fn select_range(
    editor: &mut CommandEditor,
    anchor: usize,
    head: usize,
) -> EditOutcome {
    let (Some(anchor), Some(head)) = (
        valid_boundary(&editor.line.text, anchor),
        valid_boundary(&editor.line.text, head),
    ) else {
        return EditOutcome::Ignored;
    };
    editor.completion.clear();
    editor.line.cursor = head;
    editor.line.selection = Some(EditorSelection { anchor, head });
    editor.selection_revision = editor.selection_revision.wrapping_add(1);
    EditOutcome::Updated
}

pub fn selected_text(editor: &CommandEditor) -> Option<String> {
    Some(editor.line.text[selection_range(editor)?].to_owned())
}

pub fn clear_selection(editor: &mut CommandEditor) -> EditOutcome {
    if editor.line.selection.take().is_some() {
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
    let before = editor.line.selection;
    let revision = editor.selection_revision;
    let outcome = apply_editor_input(editor, input, settings);
    if outcome == EditOutcome::Updated {
        editor.line.cursor = boundary_at_or_after(&editor.line.text, editor.line.cursor);
        if let Some(selection) = &mut editor.line.selection {
            selection.anchor = boundary_at_or_after(&editor.line.text, selection.anchor);
            selection.head = boundary_at_or_after(&editor.line.text, selection.head);
        }
    }
    undo::finish_edit(&mut editor.undo, &editor.line);
    if editor.line.selection != before && editor.selection_revision == revision {
        editor.selection_revision = editor.selection_revision.wrapping_add(1);
    }
    outcome
}

fn apply_editor_input(
    editor: &mut CommandEditor,
    input: EditorInput,
    settings: &EditorSettings,
) -> EditOutcome {
    let input = translate_vim_input(editor, input);
    completion::sync_completion_sources(editor, settings);
    if !matches!(&input, EditorInput::Insert(text) if undo::can_group_insert(text))
        && !matches!(&input, EditorInput::Vim(crate::VimKey::Text(_)))
    {
        undo::end_typing_group(&mut editor.undo);
    }
    let paste = matches!(input, EditorInput::Paste(_));
    match input {
        EditorInput::Insert(text) | EditorInput::Paste(text) => {
            if text.is_empty() {
                return EditOutcome::Ignored;
            }
            editor.vim_pending = None;
            if paste {
                undo::push_undo_snapshot(&mut editor.undo, &editor.line);
            } else {
                undo::begin_insert(&mut editor.undo, &editor.line, &text);
            }
            editor.completion.clear();
            replace_history_edit_with_draft(editor);
            replace_selection_or_insert(editor, &text);
            if settings.vim_mode && !editor.is_vim_insert_mode() {
                crate::vim::place_vim_cursor_on_inserted_text(editor);
            }
            EditOutcome::Updated
        }
        EditorInput::Vim(key) => crate::vim::apply_vim_key(editor, key),
        EditorInput::Enter => submit(editor, settings),
        EditorInput::Backspace => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(prev) = previous_grapheme_boundary(&editor.line.text, editor.line.cursor)
            else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            replace_text(editor, prev..editor.line.cursor, "");
            EditOutcome::Updated
        }
        EditorInput::Delete => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(next) = next_grapheme_boundary(&editor.line.text, editor.line.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            replace_text(editor, editor.line.cursor..next, "");
            EditOutcome::Updated
        }
        EditorInput::MoveLeft => {
            let Some(prev) = previous_grapheme_boundary(&editor.line.text, editor.line.cursor)
            else {
                return EditOutcome::Ignored;
            };
            editor.completion.clear();
            editor.line.cursor = prev;
            editor.line.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveRight => {
            if let Some(edit) = completion::accept_selected_completion(editor)
                .or_else(|| completion::accept_path_cycle(editor))
                .or_else(|| completion::accept_displayed_completion(editor, settings))
            {
                return apply_completion_edit(editor, edit);
            }
            let Some(next) = next_grapheme_boundary(&editor.line.text, editor.line.cursor) else {
                return EditOutcome::Ignored;
            };
            editor.completion.clear();
            editor.line.cursor = next;
            editor.line.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveWordLeft => {
            let Some(prev) = previous_word_start(&editor.line.text, editor.line.cursor) else {
                return EditOutcome::Ignored;
            };
            editor.completion.clear();
            editor.line.cursor = prev;
            editor.line.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveWordRight => {
            let Some(next) = next_word_end(&editor.line.text, editor.line.cursor) else {
                return EditOutcome::Ignored;
            };
            editor.completion.clear();
            editor.line.cursor = next;
            editor.line.selection = None;
            EditOutcome::Updated
        }
        EditorInput::MoveHome | EditorInput::MoveLineStart => {
            let start = if input == EditorInput::MoveHome {
                0
            } else {
                current_line_range(&editor.line.text, editor.line.cursor).0
            };
            if editor.line.cursor == start {
                EditOutcome::Ignored
            } else {
                editor.completion.clear();
                editor.line.cursor = start;
                editor.line.selection = None;
                EditOutcome::Updated
            }
        }
        EditorInput::MoveEnd | EditorInput::MoveLineEnd => {
            let end = if input == EditorInput::MoveEnd {
                editor.line.text.len()
            } else {
                current_line_range(&editor.line.text, editor.line.cursor).1
            };
            if editor.line.cursor == end {
                EditOutcome::Ignored
            } else {
                editor.completion.clear();
                editor.line.cursor = end;
                editor.line.selection = None;
                EditOutcome::Updated
            }
        }
        EditorInput::DeleteWordLeft => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(prev) = previous_word_start(&editor.line.text, editor.line.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            editor.kill_buffer = editor.line.text[prev..editor.line.cursor].to_owned();
            replace_text(editor, prev..editor.line.cursor, "");
            EditOutcome::Updated
        }
        EditorInput::DeleteWordRight => {
            if delete_selection(editor) {
                return EditOutcome::Updated;
            }
            let Some(next) = next_word_end(&editor.line.text, editor.line.cursor) else {
                return EditOutcome::Ignored;
            };
            begin_text_edit(editor);
            editor.kill_buffer = editor.line.text[editor.line.cursor..next].to_owned();
            replace_text(editor, editor.line.cursor..next, "");
            EditOutcome::Updated
        }
        EditorInput::KillToStart => {
            let (start, _) = current_line_range(&editor.line.text, editor.line.cursor);
            if editor.line.cursor == start {
                return EditOutcome::Ignored;
            }
            begin_text_edit(editor);
            editor.kill_buffer = editor.line.text[start..editor.line.cursor].to_owned();
            replace_text(editor, start..editor.line.cursor, "");
            EditOutcome::Updated
        }
        EditorInput::KillToEnd => {
            let (_, end) = current_line_range(&editor.line.text, editor.line.cursor);
            if editor.line.cursor == end {
                return EditOutcome::Ignored;
            }
            begin_text_edit(editor);
            editor.kill_buffer = editor.line.text[editor.line.cursor..end].to_owned();
            replace_text(editor, editor.line.cursor..end, "");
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
        EditorInput::Undo => restore_text_edit(editor, settings.vim_mode, UndoDirection::Undo),
        EditorInput::Redo => restore_text_edit(editor, settings.vim_mode, UndoDirection::Redo),
        EditorInput::HistoryPrevious => {
            if history::is_navigating(&editor.history) {
                return navigate_history_previous(editor, settings);
            }
            if let Some(outcome) = completion::cycle_completion_selection(
                editor,
                settings,
                CompletionDirection::Previous,
            ) {
                return outcome;
            }
            move_cursor_line(editor, LineDirection::Previous)
                .unwrap_or_else(|| history_previous(editor, settings))
        }
        EditorInput::HistoryNext => {
            if history::is_navigating(&editor.history) {
                return navigate_history_next(editor, settings);
            }
            if let Some(outcome) =
                completion::cycle_completion_selection(editor, settings, CompletionDirection::Next)
            {
                return outcome;
            }
            move_cursor_line(editor, LineDirection::Next)
                .unwrap_or_else(|| history_next(editor, settings))
        }
        EditorInput::Complete => match completion::complete_current_prefix(editor, settings) {
            CompletionAction::Edit(edit) => apply_completion_edit(editor, edit),
            CompletionAction::Outcome(outcome) => outcome,
        },
        EditorInput::Cancel => {
            if editor.line.text.is_empty() {
                EditOutcome::Ignored
            } else {
                editor.clear();
                EditOutcome::Canceled
            }
        }
    }
}

fn apply_completion_edit(
    editor: &mut CommandEditor,
    edit: CompletionEdit,
) -> EditOutcome {
    begin_text_edit(editor);
    match edit {
        CompletionEdit::Insert(text) => {
            replace_text(editor, editor.line.cursor..editor.line.cursor, &text)
        }
        CompletionEdit::Replace { range, text } => replace_text(editor, range, &text),
    }
    EditOutcome::Updated
}

fn translate_vim_input(
    editor: &mut CommandEditor,
    input: EditorInput,
) -> EditorInput {
    use crate::VimKey;
    let EditorInput::Vim(key) = input else {
        return input;
    };
    if !editor.is_vim_insert_mode() && key != VimKey::Enter {
        return EditorInput::Vim(key);
    }
    editor.vim_pending = None;
    match key {
        VimKey::Text(text) => EditorInput::Insert(text),
        VimKey::Escape => EditorInput::Vim(key),
        VimKey::Enter => EditorInput::Enter,
        VimKey::ShiftEnter => EditorInput::Insert("\n".to_owned()),
        VimKey::Backspace => EditorInput::Backspace,
        VimKey::Delete => EditorInput::Delete,
        VimKey::ArrowLeft => EditorInput::MoveLeft,
        VimKey::ArrowRight => EditorInput::MoveRight,
        VimKey::ArrowUp => EditorInput::HistoryPrevious,
        VimKey::ArrowDown => EditorInput::HistoryNext,
        VimKey::Home => EditorInput::MoveHome,
        VimKey::End => EditorInput::MoveEnd,
        VimKey::Tab => EditorInput::Complete,
    }
}

pub(crate) enum UndoDirection {
    Undo,
    Redo,
}

pub(crate) fn restore_text_edit(
    editor: &mut CommandEditor,
    vim_mode: bool,
    direction: UndoDirection,
) -> EditOutcome {
    editor.vim_pending = None;
    let restored = match direction {
        UndoDirection::Undo => undo::undo_text_edit(&mut editor.undo, &mut editor.line),
        UndoDirection::Redo => undo::redo_text_edit(&mut editor.undo, &mut editor.line),
    };
    if !restored {
        return EditOutcome::Ignored;
    }
    editor.completion.clear();
    history::clear(&mut editor.history);
    if vim_mode && !editor.is_vim_insert_mode() {
        crate::vim::normalize_vim_normal_cursor(editor);
    }
    EditOutcome::Updated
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
    undo::push_undo_snapshot(&mut editor.undo, &editor.line);
    editor.completion.clear();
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
    let range = selection_range(editor).unwrap_or(editor.line.cursor..editor.line.cursor);
    replace_text(editor, range, text);
}

fn selection_range(editor: &CommandEditor) -> Option<Range<usize>> {
    let selection = editor.line.selection?;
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
    editor.line.text.replace_range(range, text);
    editor.line.cursor = cursor;
    editor.line.selection = None;
}

fn navigate_history_previous(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> EditOutcome {
    match history_previous(editor, settings) {
        EditOutcome::Ignored => completion::advance_history_completion_selection(editor, settings)
            .unwrap_or(EditOutcome::Ignored),
        outcome => outcome,
    }
}

fn navigate_history_next(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> EditOutcome {
    if let Some(outcome) = completion::retreat_history_completion_selection(editor) {
        return outcome;
    }
    history_next(editor, settings)
}

fn history_previous(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> EditOutcome {
    let navigation = history::previous(
        &mut editor.history,
        &editor.line.text,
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
        &editor.line.text,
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
    editor.completion.clear();
    match navigation {
        history::HistoryNavigation::Command(command) => {
            undo::end_typing_group(&mut editor.undo);
            if editor.history.draft.is_none() {
                editor.history.draft = Some(history::Draft {
                    line: std::mem::take(&mut editor.line),
                    undo: std::mem::take(&mut editor.undo),
                });
            }
            editor.undo = undo::UndoHistory::default();
            editor.line.text = command;
            editor.line.cursor = editor.line.text.len();
            editor.line.selection = None;
        }
        history::HistoryNavigation::Draft(draft) => {
            editor.line = draft.line;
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
    let target = adjacent_line_target(&editor.line.text, editor.line.cursor, direction)?;
    editor.completion.clear();
    editor.line.cursor = target;
    editor.line.selection = None;
    Some(EditOutcome::Updated)
}

/// Keep the cursor's grapheme column on the adjacent line, clamping to its end.
/// Returns no target at the first or last line when moving past the buffer.
pub(crate) fn adjacent_line_target(
    text: &str,
    cursor: usize,
    direction: LineDirection,
) -> Option<usize> {
    let (start, end) = current_line_range(text, cursor);
    let (target_start, target_end) = match direction {
        LineDirection::Previous => {
            let end = start.checked_sub(1)?;
            (
                text[..end].rfind('\n').map_or(0, |newline| newline + 1),
                end,
            )
        }
        LineDirection::Next => {
            if end == text.len() {
                return None;
            }
            let start = end + 1;
            (
                start,
                text[start..]
                    .find('\n')
                    .map_or(text.len(), |offset| start + offset),
            )
        }
    };
    let column = text[start..cursor].graphemes(true).count();
    let target_cursor = text[target_start..target_end]
        .grapheme_indices(true)
        .nth(column)
        .map_or(target_end, |(offset, _)| target_start + offset);
    Some(target_cursor)
}

pub(crate) fn current_line_range(
    text: &str,
    cursor: usize,
) -> (usize, usize) {
    let start = text[..cursor].rfind('\n').map_or(0, |newline| newline + 1);
    let end = text[cursor..]
        .find('\n')
        .map_or(text.len(), |offset| cursor + offset);
    (start, end)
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
    fn vim_insert_replacing_selection_increments_revision_once() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Vim(crate::VimKey::Text("i".into())),
            &settings,
        );
        apply_input(
            &mut editor,
            EditorInput::Vim(crate::VimKey::Text("abc".into())),
            &settings,
        );
        select_range(&mut editor, 1, 2);
        let revision = editor.selection_revision();

        let outcome = apply_input(
            &mut editor,
            EditorInput::Vim(crate::VimKey::Text("x".into())),
            &settings,
        );

        assert_eq!(outcome, EditOutcome::Updated);
        assert_eq!(editor.line.text, "axc");
        assert_eq!(editor.selection(), None);
        assert_eq!(editor.selection_revision(), revision + 1);
    }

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

        let mut cursor = editor.line.text.len();
        for grapheme in graphemes.iter().rev() {
            cursor -= grapheme.len();
            assert_eq!(
                apply_input(&mut editor, EditorInput::MoveLeft, &settings),
                EditOutcome::Updated,
            );
            assert_eq!(editor.line.cursor, cursor);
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
            assert_eq!(editor.line.cursor, cursor);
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
            syntax: crate::ShellSyntax::PowerShell,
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
    fn history_arrows_prioritize_recent_entries_over_prefix_and_fuzzy_matches() {
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("echo cargo"),
                HistoryEntry::external("cargo clippy"),
                HistoryEntry::external("git status"),
                HistoryEntry::external("cargo"),
            ]
            .into(),
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
        let first = editor.displayed_view(&settings);
        assert_eq!(first.text, "cargo");
        assert_eq!(first.completion.as_deref(), Some(" clippy"));
        assert_eq!(first.candidates, ["cargo clippy", "echo cargo"]);

        let mut down_from_first = editor.clone();
        assert_eq!(
            apply_input(&mut down_from_first, EditorInput::HistoryNext, &settings),
            EditOutcome::Updated
        );
        assert_eq!(down_from_first.displayed_view(&settings).text, "");

        for (input, expected) in [
            (EditorInput::HistoryPrevious, "git status"),
            (EditorInput::HistoryPrevious, "cargo clippy"),
            (EditorInput::HistoryPrevious, "echo cargo"),
            (EditorInput::HistoryNext, "cargo clippy"),
            (EditorInput::HistoryNext, "git status"),
            (EditorInput::HistoryNext, "cargo"),
            (EditorInput::HistoryNext, ""),
        ] {
            assert_eq!(
                apply_input(&mut editor, input, &settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.displayed_view(&settings).text, expected);
        }
    }

    #[test]
    fn history_navigation_falls_back_to_prefix_then_fuzzy_at_oldest_entry() {
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("echo cargo"),
                HistoryEntry::external("cargo test"),
                HistoryEntry::external("cargo clippy"),
                HistoryEntry::external("cargo"),
                HistoryEntry::external("git status"),
                HistoryEntry::external("ls"),
            ]
            .into(),
            max_history: 3,
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        for expected in ["ls", "git status"] {
            assert_eq!(
                apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.displayed_view(&settings).text, expected);
        }

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        let oldest = editor.displayed_view(&settings);
        assert_eq!(oldest.text, "cargo");
        assert_eq!(oldest.completion.as_deref(), Some(" clippy"));
        assert_eq!(
            oldest.candidates,
            ["cargo clippy", "cargo test", "echo cargo"]
        );
        assert_eq!(oldest.candidate_index, 0);

        // Exhausting recent history falls back to prefix then fuzzy candidates.
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        let second_prefix = editor.displayed_view(&settings);
        assert_eq!(second_prefix.text, "cargo");
        assert_eq!(second_prefix.completion.as_deref(), Some(" test"));
        assert_eq!(second_prefix.candidate_index, 1);

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        let fuzzy = editor.displayed_view(&settings);
        assert_eq!(fuzzy.text, "cargo");
        assert_eq!(fuzzy.completion, None);
        assert_eq!(fuzzy.candidate_index, 2);

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Ignored
        );
        assert_eq!(editor.displayed_view(&settings).candidate_index, 2);

        let mut accepted = editor.clone();
        assert_eq!(
            apply_input(&mut accepted, EditorInput::Complete, &settings),
            EditOutcome::Updated
        );
        assert_eq!(accepted.displayed_view(&settings).text, "echo cargo");

        // Down steps back through the fallback selection before newer history.
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryNext, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.displayed_view(&settings).candidate_index, 1);
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryNext, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.displayed_view(&settings).candidate_index, 0);
        for expected in ["git status", "ls", ""] {
            assert_eq!(
                apply_input(&mut editor, EditorInput::HistoryNext, &settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.displayed_view(&settings).text, expected);
        }
    }

    #[test]
    fn recalled_line_prioritizes_recent_history_and_accepts_highlighted_fuzzy_matches() {
        let recent_settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo build"),
                HistoryEntry::external("git status"),
                HistoryEntry::external("cgb"),
            ]
            .into(),
            ..EditorSettings::default()
        };
        for (arrow, expected) in [
            (EditorInput::HistoryPrevious, "git status"),
            (EditorInput::HistoryNext, ""),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::HistoryPrevious, &recent_settings);
            let recalled = editor.displayed_view(&recent_settings);
            assert_eq!(recalled.text, "cgb");
            assert_eq!(recalled.candidates, ["cargo build"]);
            assert_eq!(recalled.candidate_index, 0);
            assert_eq!(recalled.completion, None);
            assert_eq!(
                apply_input(&mut editor, arrow, &recent_settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.displayed_view(&recent_settings).text, expected);
        }

        // During history navigation, Tab and Right accept the highlighted fuzzy
        // suggestion even when older history entries still exist.
        for accept in [EditorInput::Complete, EditorInput::MoveRight] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::HistoryPrevious, &recent_settings);
            let recalled = editor.displayed_view(&recent_settings);
            assert_eq!(recalled.candidates, ["cargo build"]);
            assert_eq!(recalled.candidate_index, 0);
            assert_eq!(recalled.completion, None);
            assert_eq!(
                apply_input(&mut editor, accept, &recent_settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.displayed_view(&recent_settings).text, "cargo build");
        }

        // At the oldest entry, a single fuzzy candidate is already highlighted
        // and acceptable, so Up ignores and preserves the displayed offer.
        let single_oldest_settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo build"),
                HistoryEntry::external("cgb"),
            ]
            .into(),
            max_history: 1,
            ..EditorSettings::default()
        };
        let refreshed_oldest_settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo bench"),
                HistoryEntry::external("cgb"),
            ]
            .into(),
            max_history: 1,
            ..EditorSettings::default()
        };
        for accept in [EditorInput::Complete, EditorInput::MoveRight] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::HistoryPrevious,
                &single_oldest_settings,
            );
            let recalled = editor.displayed_view(&single_oldest_settings);
            assert_eq!(recalled.text, "cgb");
            assert_eq!(recalled.candidates, ["cargo build"]);
            assert_eq!(recalled.candidate_index, 0);
            assert_eq!(recalled.completion, None);
            assert_eq!(
                apply_input(
                    &mut editor,
                    EditorInput::HistoryPrevious,
                    &refreshed_oldest_settings,
                ),
                EditOutcome::Ignored
            );
            assert_eq!(
                apply_input(&mut editor, accept, &refreshed_oldest_settings),
                EditOutcome::Updated
            );
            assert_eq!(
                editor.displayed_view(&refreshed_oldest_settings).text,
                "cargo build"
            );
        }

        // With multiple fuzzy candidates at the oldest entry, Up advances
        // directly from candidate 0 to candidate 1, and Down steps back before
        // returning to newer history.
        let multi_oldest_settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo build"),
                HistoryEntry::external("cargo bench"),
                HistoryEntry::external("cgb"),
                HistoryEntry::external("ls"),
            ]
            .into(),
            max_history: 2,
            ..EditorSettings::default()
        };
        for accept in [EditorInput::Complete, EditorInput::MoveRight] {
            let mut editor = CommandEditor::new();
            assert_eq!(
                apply_input(
                    &mut editor,
                    EditorInput::HistoryPrevious,
                    &multi_oldest_settings,
                ),
                EditOutcome::Updated
            );
            assert_eq!(editor.displayed_view(&multi_oldest_settings).text, "ls");
            assert_eq!(
                apply_input(
                    &mut editor,
                    EditorInput::HistoryPrevious,
                    &multi_oldest_settings,
                ),
                EditOutcome::Updated
            );
            let recalled = editor.displayed_view(&multi_oldest_settings);
            assert_eq!(recalled.text, "cgb");
            assert_eq!(recalled.candidates, ["cargo bench", "cargo build"]);
            assert_eq!(recalled.candidate_index, 0);
            assert_eq!(recalled.completion, None);

            assert_eq!(
                apply_input(
                    &mut editor,
                    EditorInput::HistoryPrevious,
                    &multi_oldest_settings,
                ),
                EditOutcome::Updated
            );
            let second = editor.displayed_view(&multi_oldest_settings);
            assert_eq!(second.text, "cgb");
            assert_eq!(second.candidate_index, 1);
            assert_eq!(second.completion, None);

            assert_eq!(
                apply_input(
                    &mut editor,
                    EditorInput::HistoryPrevious,
                    &multi_oldest_settings,
                ),
                EditOutcome::Ignored
            );

            let mut returning = editor.clone();
            assert_eq!(
                apply_input(
                    &mut returning,
                    EditorInput::HistoryNext,
                    &multi_oldest_settings,
                ),
                EditOutcome::Updated
            );
            assert_eq!(
                returning
                    .displayed_view(&multi_oldest_settings)
                    .candidate_index,
                0
            );
            assert_eq!(
                apply_input(
                    &mut returning,
                    EditorInput::HistoryNext,
                    &multi_oldest_settings,
                ),
                EditOutcome::Updated
            );
            assert_eq!(returning.displayed_view(&multi_oldest_settings).text, "ls");

            assert_eq!(
                apply_input(&mut editor, accept, &multi_oldest_settings),
                EditOutcome::Updated
            );
            assert_eq!(
                editor.displayed_view(&multi_oldest_settings).text,
                "cargo build"
            );
        }
    }

    #[test]
    fn typed_prefix_still_prioritizes_prefix_then_fuzzy_over_recent_history() {
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo old"),
                HistoryEntry::external("echo ca"),
                HistoryEntry::external("git status"),
            ]
            .into(),
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("ca".into()), &settings);
        let view = editor.displayed_view(&settings);
        assert_eq!(view.completion.as_deref(), Some("rgo old"));
        assert_eq!(view.candidates, ["cargo old", "echo ca"]);
        assert_eq!(view.candidate_index, 0);

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryNext, &settings),
            EditOutcome::Updated
        );
        let fuzzy = editor.displayed_view(&settings);
        assert_eq!(fuzzy.text, "ca");
        assert_eq!(fuzzy.completion, None);
        assert_eq!(fuzzy.candidate_index, 1);

        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings),
            EditOutcome::Updated
        );
        let prefix = editor.displayed_view(&settings);
        assert_eq!(prefix.text, "ca");
        assert_eq!(prefix.completion.as_deref(), Some("rgo old"));
        assert_eq!(prefix.candidate_index, 0);
    }

    #[test]
    fn ignored_up_at_oldest_entry_preserves_displayed_single_prefix_offer() {
        let original = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo clippy"),
                HistoryEntry::external("cargo"),
            ]
            .into(),
            max_history: 1,
            ..EditorSettings::default()
        };
        let updated = EditorSettings {
            history_entries: [
                HistoryEntry::external("cargo secret"),
                HistoryEntry::external("cargo"),
            ]
            .into(),
            max_history: 1,
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::HistoryPrevious, &original);
        assert_eq!(
            editor.displayed_view(&original).completion.as_deref(),
            Some(" clippy")
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::HistoryPrevious, &updated),
            EditOutcome::Ignored
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &updated),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&updated).text, "cargo clippy");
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

use unicode_segmentation::UnicodeSegmentation;

use crate::CommandEditor;
use crate::EditOutcome;
use crate::EditorInput;
use crate::EditorSettings;
use crate::completion::clear_completion_state;
use crate::editing::LineDirection;
use crate::editing::adjacent_line_target;
use crate::editing::apply_input;
use crate::editing::begin_text_edit;
use crate::editing::line_index_at_cursor;
use crate::editing::line_ranges;
use crate::editing::next_grapheme_boundary;
use crate::editing::previous_grapheme_boundary;
use crate::editing::replace_selection_or_insert;
use crate::undo::undo_text_edit;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VimKey {
    Text(String),
    Escape,
    Enter,
    ShiftEnter,
    Backspace,
    Delete,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Home,
    End,
    Tab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimMode {
    Normal,
    Insert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VimOperator {
    Delete,
    Yank,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VimPending {
    Operator(VimOperator),
    OperatorG(VimOperator),
    G,
}

pub(super) fn apply_vim_key(
    editor: &mut CommandEditor,
    key: VimKey,
    settings: &EditorSettings,
) -> EditOutcome {
    match editor.vim_mode {
        VimMode::Insert => apply_vim_insert_key(editor, key, settings),
        VimMode::Normal => apply_vim_normal_key(editor, key, settings),
    }
}

fn apply_vim_insert_key(
    editor: &mut CommandEditor,
    key: VimKey,
    settings: &EditorSettings,
) -> EditOutcome {
    editor.vim_pending = None;
    match key {
        VimKey::Text(text) => apply_input(editor, EditorInput::Insert(text), settings),
        VimKey::Escape => {
            let (line_start, _) = current_line_range(&editor.buffer, editor.cursor);
            if editor.cursor > line_start {
                editor.cursor =
                    previous_grapheme_boundary(&editor.buffer, editor.cursor).unwrap_or(line_start);
            }
            editor.vim_mode = VimMode::Normal;
            EditOutcome::Updated
        }
        VimKey::Enter => apply_input(editor, EditorInput::Enter, settings),
        VimKey::ShiftEnter => apply_input(editor, EditorInput::Insert("\n".to_owned()), settings),
        VimKey::Backspace => apply_input(editor, EditorInput::Backspace, settings),
        VimKey::Delete => apply_input(editor, EditorInput::Delete, settings),
        VimKey::ArrowLeft => apply_input(editor, EditorInput::MoveLeft, settings),
        VimKey::ArrowRight => apply_input(editor, EditorInput::MoveRight, settings),
        VimKey::ArrowUp => apply_input(editor, EditorInput::HistoryPrevious, settings),
        VimKey::ArrowDown => apply_input(editor, EditorInput::HistoryNext, settings),
        VimKey::Home => apply_input(editor, EditorInput::MoveHome, settings),
        VimKey::End => apply_input(editor, EditorInput::MoveEnd, settings),
        VimKey::Tab => apply_input(editor, EditorInput::Complete, settings),
    }
}

fn apply_vim_normal_key(
    editor: &mut CommandEditor,
    key: VimKey,
    settings: &EditorSettings,
) -> EditOutcome {
    if !matches!(&key, VimKey::Text(_)) {
        editor.vim_pending = None;
    }
    match key {
        VimKey::Text(text) => apply_vim_normal_text(editor, &text),
        VimKey::Escape => EditOutcome::Updated,
        VimKey::Enter => apply_input(editor, EditorInput::Enter, settings),
        VimKey::ArrowLeft => apply_vim_motion(editor, VimMotion::Left),
        VimKey::ArrowRight => apply_vim_motion(editor, VimMotion::Right),
        VimKey::ArrowUp => apply_vim_motion(editor, VimMotion::LineUp),
        VimKey::ArrowDown => apply_vim_motion(editor, VimMotion::LineDown),
        VimKey::Home => apply_vim_motion(editor, VimMotion::Start),
        VimKey::End => apply_vim_motion(editor, VimMotion::End),
        VimKey::ShiftEnter | VimKey::Backspace | VimKey::Delete | VimKey::Tab => {
            EditOutcome::Ignored
        }
    }
}

fn apply_vim_normal_text(
    editor: &mut CommandEditor,
    text: &str,
) -> EditOutcome {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return EditOutcome::Ignored;
    };
    if chars.next().is_some() {
        editor.vim_pending = None;
        return EditOutcome::Ignored;
    }

    if let Some(pending) = editor.vim_pending.take() {
        return apply_vim_pending(editor, pending, ch);
    }

    match ch {
        'i' => {
            editor.vim_mode = VimMode::Insert;
            EditOutcome::Updated
        }
        'a' => {
            editor.vim_mode = VimMode::Insert;
            move_vim_cursor(editor, vim_motion_target(editor, VimMotion::Right));
            EditOutcome::Updated
        }
        'A' => {
            editor.vim_mode = VimMode::Insert;
            move_vim_cursor(editor, vim_motion_target(editor, VimMotion::LineEnd));
            EditOutcome::Updated
        }
        'o' => vim_open_line(editor, OpenLinePlacement::Below),
        'O' => vim_open_line(editor, OpenLinePlacement::Above),
        'h' => apply_vim_motion(editor, VimMotion::Left),
        'j' => apply_vim_motion(editor, VimMotion::LineDown),
        'k' => apply_vim_motion(editor, VimMotion::LineUp),
        'l' => apply_vim_motion(editor, VimMotion::Right),
        '{' => apply_vim_motion(editor, VimMotion::ParagraphPrevious),
        '}' => apply_vim_motion(editor, VimMotion::ParagraphNext),
        'w' => apply_vim_motion(editor, VimMotion::WordStart),
        'b' => apply_vim_motion(editor, VimMotion::WordBack),
        'e' => apply_vim_motion(editor, VimMotion::WordEnd),
        'W' => apply_vim_motion(editor, VimMotion::WhitespaceWordStart),
        'B' => apply_vim_motion(editor, VimMotion::WhitespaceWordBack),
        'E' => apply_vim_motion(editor, VimMotion::WhitespaceWordEnd),
        '0' => apply_vim_motion(editor, VimMotion::LineStart),
        '^' => apply_vim_motion(editor, VimMotion::LineFirstNonBlank),
        '$' => apply_vim_motion(editor, VimMotion::LineEnd),
        'u' => undo_text_edit(editor, true),
        'x' => vim_delete_under_cursor(editor),
        'D' => apply_vim_operator_motion(editor, VimOperator::Delete, VimMotion::LineEnd),
        'd' => {
            editor.vim_pending = Some(VimPending::Operator(VimOperator::Delete));
            EditOutcome::Updated
        }
        'y' => {
            editor.vim_pending = Some(VimPending::Operator(VimOperator::Yank));
            EditOutcome::Updated
        }
        'p' => vim_paste(editor, PastePlacement::After),
        'P' => vim_paste(editor, PastePlacement::Before),
        'g' => {
            editor.vim_pending = Some(VimPending::G);
            EditOutcome::Updated
        }
        'G' => apply_vim_motion(editor, VimMotion::End),
        _ => EditOutcome::Ignored,
    }
}

fn apply_vim_pending(
    editor: &mut CommandEditor,
    pending: VimPending,
    ch: char,
) -> EditOutcome {
    match pending {
        VimPending::G => {
            if ch == 'g' {
                apply_vim_motion(editor, VimMotion::Start)
            } else {
                EditOutcome::Ignored
            }
        }
        VimPending::Operator(operator) => {
            if ch == 'd' && operator == VimOperator::Delete {
                return vim_delete_current_line(editor);
            }
            if ch == 'y' && operator == VimOperator::Yank {
                return vim_yank_current_line(editor);
            }
            if ch == 'g' {
                editor.vim_pending = Some(VimPending::OperatorG(operator));
                return EditOutcome::Updated;
            }
            let Some(motion) = vim_motion_from_char(ch) else {
                return EditOutcome::Ignored;
            };
            apply_vim_operator_motion(editor, operator, motion)
        }
        VimPending::OperatorG(operator) => {
            if ch == 'g' {
                apply_vim_operator_motion(editor, operator, VimMotion::Start)
            } else {
                EditOutcome::Ignored
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VimMotion {
    Left,
    Right,
    LineUp,
    LineDown,
    ParagraphPrevious,
    ParagraphNext,
    WordStart,
    WordBack,
    WordEnd,
    WhitespaceWordStart,
    WhitespaceWordBack,
    WhitespaceWordEnd,
    LineStart,
    LineFirstNonBlank,
    LineEnd,
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PastePlacement {
    Before,
    After,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenLinePlacement {
    Above,
    Below,
}

fn vim_motion_from_char(ch: char) -> Option<VimMotion> {
    match ch {
        'h' => Some(VimMotion::Left),
        'j' => Some(VimMotion::LineDown),
        'k' => Some(VimMotion::LineUp),
        'l' => Some(VimMotion::Right),
        '{' => Some(VimMotion::ParagraphPrevious),
        '}' => Some(VimMotion::ParagraphNext),
        'w' => Some(VimMotion::WordStart),
        'b' => Some(VimMotion::WordBack),
        'e' => Some(VimMotion::WordEnd),
        'W' => Some(VimMotion::WhitespaceWordStart),
        'B' => Some(VimMotion::WhitespaceWordBack),
        'E' => Some(VimMotion::WhitespaceWordEnd),
        '0' => Some(VimMotion::LineStart),
        '^' => Some(VimMotion::LineFirstNonBlank),
        '$' => Some(VimMotion::LineEnd),
        'G' => Some(VimMotion::End),
        _ => None,
    }
}

fn apply_vim_motion(
    editor: &mut CommandEditor,
    motion: VimMotion,
) -> EditOutcome {
    let target = vim_motion_target(editor, motion);
    move_vim_cursor(editor, target)
}

fn apply_vim_operator_motion(
    editor: &mut CommandEditor,
    operator: VimOperator,
    motion: VimMotion,
) -> EditOutcome {
    let target = vim_motion_target(editor, motion);
    let target = match motion {
        VimMotion::WordEnd | VimMotion::WhitespaceWordEnd => {
            // The destination is inclusive, except at an empty final line
            // where the cursor already sits at the end of the buffer.
            target.map(|end| next_grapheme_boundary(&editor.buffer, end).unwrap_or(end))
        }
        VimMotion::WordStart | VimMotion::WhitespaceWordStart => {
            let (_, line_end) = current_line_range(&editor.buffer, editor.cursor);
            Some(target.map_or(line_end, |next| next.min(line_end)))
        }
        _ => target,
    };
    let Some(target) = target else {
        return EditOutcome::Ignored;
    };
    if matches!(
        motion,
        VimMotion::LineUp | VimMotion::LineDown | VimMotion::Start | VimMotion::End
    ) {
        let (first, last) = ordered_range(editor.cursor, target);
        let (mut start, _) = current_line_range(&editor.buffer, first);
        let (_, mut end) = current_line_range(&editor.buffer, last);
        if end < editor.buffer.len() {
            end += 1;
        } else {
            start = start.saturating_sub(1);
        }
        return match operator {
            VimOperator::Delete => vim_delete_range(editor, start, end),
            VimOperator::Yank => {
                editor.kill_buffer = editor.buffer[start..end].to_owned();
                EditOutcome::Updated
            }
        };
    }
    let (start, end) = ordered_range(editor.cursor, target);
    if start == end {
        return EditOutcome::Ignored;
    }
    editor.kill_buffer = editor.buffer[start..end].to_owned();
    match operator {
        VimOperator::Yank => EditOutcome::Updated,
        VimOperator::Delete => vim_delete_range(editor, start, end),
    }
}

fn move_vim_cursor(
    editor: &mut CommandEditor,
    target: Option<usize>,
) -> EditOutcome {
    let Some(mut target) = target else {
        return EditOutcome::Ignored;
    };
    if editor.vim_mode == VimMode::Normal
        && (target == editor.buffer.len() || editor.buffer.as_bytes().get(target) == Some(&b'\n'))
    {
        target = normal_line_position(&editor.buffer, target);
    }
    if target == editor.cursor {
        return EditOutcome::Ignored;
    }
    clear_completion_state(editor);
    editor.cursor = target;
    editor.selection = None;
    EditOutcome::Updated
}

fn vim_motion_target(
    editor: &CommandEditor,
    motion: VimMotion,
) -> Option<usize> {
    match motion {
        VimMotion::Left => previous_grapheme_boundary(&editor.buffer, editor.cursor)
            .filter(|&target| !editor.buffer[target..editor.cursor].contains('\n')),
        VimMotion::Right => next_grapheme_boundary(&editor.buffer, editor.cursor)
            .filter(|&target| !editor.buffer[editor.cursor..target].contains('\n')),
        VimMotion::LineUp => {
            adjacent_line_target(&editor.buffer, editor.cursor, LineDirection::Previous)
        }
        VimMotion::LineDown => {
            adjacent_line_target(&editor.buffer, editor.cursor, LineDirection::Next)
        }
        VimMotion::ParagraphPrevious => previous_paragraph_start(&editor.buffer, editor.cursor),
        VimMotion::ParagraphNext => next_paragraph_start(&editor.buffer, editor.cursor),
        VimMotion::WordStart => next_vim_word_start(&editor.buffer, editor.cursor, false),
        VimMotion::WordBack => previous_vim_word_start(&editor.buffer, editor.cursor, false),
        VimMotion::WordEnd => vim_word_end_position(&editor.buffer, editor.cursor, false),
        VimMotion::WhitespaceWordStart => next_vim_word_start(&editor.buffer, editor.cursor, true),
        VimMotion::WhitespaceWordBack => {
            previous_vim_word_start(&editor.buffer, editor.cursor, true)
        }
        VimMotion::WhitespaceWordEnd => vim_word_end_position(&editor.buffer, editor.cursor, true),
        VimMotion::LineStart => Some(current_line_range(&editor.buffer, editor.cursor).0),
        VimMotion::LineFirstNonBlank => {
            Some(current_line_first_nonblank(&editor.buffer, editor.cursor))
        }
        VimMotion::LineEnd => Some(current_line_range(&editor.buffer, editor.cursor).1),
        VimMotion::Start => Some(0),
        VimMotion::End => Some(editor.buffer.len()),
    }
}

fn vim_delete_current_line(editor: &mut CommandEditor) -> EditOutcome {
    let (start, end) = current_line_delete_range(&editor.buffer, editor.cursor);
    vim_delete_range(editor, start, end)
}

fn vim_delete_under_cursor(editor: &mut CommandEditor) -> EditOutcome {
    let Some(end) = vim_motion_target(editor, VimMotion::Right) else {
        return EditOutcome::Ignored;
    };
    vim_delete_range(editor, editor.cursor, end)
}

fn vim_yank_current_line(editor: &mut CommandEditor) -> EditOutcome {
    let (start, end) = current_line_range(&editor.buffer, editor.cursor);
    if start == end {
        return EditOutcome::Ignored;
    }
    editor.kill_buffer = editor.buffer[start..end].to_owned();
    EditOutcome::Updated
}

fn vim_open_line(
    editor: &mut CommandEditor,
    placement: OpenLinePlacement,
) -> EditOutcome {
    let (line_start, line_end) = current_line_range(&editor.buffer, editor.cursor);
    let insert_at = match placement {
        OpenLinePlacement::Above => line_start,
        OpenLinePlacement::Below if line_end < editor.buffer.len() => line_end + '\n'.len_utf8(),
        OpenLinePlacement::Below => line_end,
    };
    let cursor = match placement {
        OpenLinePlacement::Above => insert_at,
        OpenLinePlacement::Below if line_end < editor.buffer.len() => insert_at,
        OpenLinePlacement::Below => insert_at + '\n'.len_utf8(),
    };

    begin_text_edit(editor);
    editor.selection = None;
    editor.buffer.insert(insert_at, '\n');
    editor.cursor = cursor;
    editor.vim_mode = VimMode::Insert;
    EditOutcome::Updated
}

fn vim_delete_range(
    editor: &mut CommandEditor,
    start: usize,
    end: usize,
) -> EditOutcome {
    if start == end {
        return EditOutcome::Ignored;
    }
    begin_text_edit(editor);
    editor.kill_buffer = editor.buffer[start..end].to_owned();
    editor.buffer.drain(start..end);
    editor.selection = None;
    editor.cursor = start.min(editor.buffer.len());
    normalize_vim_normal_cursor(editor);
    EditOutcome::Updated
}

fn vim_paste(
    editor: &mut CommandEditor,
    placement: PastePlacement,
) -> EditOutcome {
    if editor.kill_buffer.is_empty() {
        return EditOutcome::Ignored;
    }
    let text = editor.kill_buffer.clone();
    let cursor = match placement {
        PastePlacement::Before => editor.cursor,
        PastePlacement::After => {
            vim_motion_target(editor, VimMotion::Right).unwrap_or(editor.cursor)
        }
    };
    begin_text_edit(editor);
    editor.cursor = cursor;
    replace_selection_or_insert(editor, &text);
    place_vim_cursor_on_inserted_text(editor);
    EditOutcome::Updated
}

pub(super) fn place_vim_cursor_on_inserted_text(editor: &mut CommandEditor) {
    editor.cursor = previous_grapheme_boundary(&editor.buffer, editor.cursor).unwrap_or(0);
    normalize_vim_normal_cursor(editor);
}

pub(super) fn normalize_vim_normal_cursor(editor: &mut CommandEditor) {
    editor.cursor = normal_line_position(&editor.buffer, editor.cursor);
}

fn normal_line_position(
    text: &str,
    cursor: usize,
) -> usize {
    let (start, end) = current_line_range(text, cursor.min(text.len()));
    if start < end && cursor >= end {
        previous_grapheme_boundary(text, end).unwrap_or(start)
    } else {
        cursor
    }
}

fn ordered_range(
    first: usize,
    second: usize,
) -> (usize, usize) {
    if first <= second {
        (first, second)
    } else {
        (second, first)
    }
}

pub(crate) fn current_line_range(
    text: &str,
    cursor: usize,
) -> (usize, usize) {
    let lines = line_ranges(text);
    lines[line_index_at_cursor(&lines, cursor)]
}

fn current_line_first_nonblank(
    text: &str,
    cursor: usize,
) -> usize {
    let (start, end) = current_line_range(text, cursor);
    text[start..end]
        .grapheme_indices(true)
        .find(|(_, grapheme)| !grapheme.starts_with(char::is_whitespace))
        .map(|(idx, _)| start + idx)
        .unwrap_or(start)
}

fn current_line_delete_range(
    text: &str,
    cursor: usize,
) -> (usize, usize) {
    let lines = line_ranges(text);
    let line_idx = line_index_at_cursor(&lines, cursor);
    let (mut start, line_end) = lines[line_idx];
    let mut end = line_end;
    if end < text.len() {
        end += '\n'.len_utf8();
    } else if start > 0 {
        start -= '\n'.len_utf8();
    }
    (start, end)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VimWordClass {
    Word,
    Punctuation,
}

fn next_vim_word_start(
    text: &str,
    cursor: usize,
    whitespace_delimited: bool,
) -> Option<usize> {
    vim_word_spans(text, whitespace_delimited)
        .into_iter()
        .map(|(start, _)| start)
        .find(|start| *start > cursor)
}

fn next_vim_word_end(
    text: &str,
    cursor: usize,
    whitespace_delimited: bool,
) -> Option<usize> {
    vim_word_spans(text, whitespace_delimited)
        .into_iter()
        .map(|(_, end)| end)
        .find(|end| *end > cursor)
}

fn vim_word_end_position(
    text: &str,
    cursor: usize,
    whitespace_delimited: bool,
) -> Option<usize> {
    // If the cursor is already on a word's final grapheme, skip that word.
    let after_cursor = next_grapheme_boundary(text, cursor)?;
    if let Some(end) = next_vim_word_end(text, after_cursor, whitespace_delimited) {
        previous_grapheme_boundary(text, end)
    } else {
        Some(normal_line_position(text, text.len()))
    }
}

fn previous_vim_word_start(
    text: &str,
    cursor: usize,
    whitespace_delimited: bool,
) -> Option<usize> {
    vim_word_spans(text, whitespace_delimited)
        .into_iter()
        .map(|(start, _)| start)
        .take_while(|start| *start < cursor)
        .last()
}

fn vim_word_spans(
    text: &str,
    whitespace_delimited: bool,
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut current: Option<(usize, usize, VimWordClass)> = None;

    for (idx, grapheme) in text.grapheme_indices(true) {
        let end = idx + grapheme.len();
        let Some(class) = vim_word_class(grapheme, whitespace_delimited) else {
            if let Some((start, span_end, _)) = current.take() {
                spans.push((start, span_end));
            }
            continue;
        };

        match current {
            Some((start, _, existing)) if existing == class => {
                current = Some((start, end, existing));
            }
            Some((start, span_end, _)) => {
                spans.push((start, span_end));
                current = Some((idx, end, class));
            }
            None => current = Some((idx, end, class)),
        }
    }

    if let Some((start, end, _)) = current {
        spans.push((start, end));
    }
    spans
}

fn vim_word_class(
    grapheme: &str,
    whitespace_delimited: bool,
) -> Option<VimWordClass> {
    let ch = grapheme.chars().next()?;
    if ch.is_whitespace() {
        return None;
    }
    if whitespace_delimited || ch.is_alphanumeric() || ch == '_' {
        Some(VimWordClass::Word)
    } else {
        Some(VimWordClass::Punctuation)
    }
}

fn previous_paragraph_start(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    paragraph_starts(text)
        .into_iter()
        .take_while(|start| *start < cursor)
        .last()
        .or(Some(0))
}

fn next_paragraph_start(
    text: &str,
    cursor: usize,
) -> Option<usize> {
    paragraph_starts(text)
        .into_iter()
        .find(|start| *start > cursor)
        .or(Some(text.len()))
}

fn paragraph_starts(text: &str) -> Vec<usize> {
    let lines = line_ranges(text);
    let mut starts = vec![0];
    for pair in lines.windows(2) {
        let (line_start, line_end) = pair[0];
        if text[line_start..line_end].trim().is_empty() {
            starts.push(pair[1].0);
        }
    }
    starts.dedup();
    starts
}

#[cfg(test)]
mod tests {
    use crate::CommandEditor;
    use crate::CommandEditorCursorStyle;
    use crate::EditOutcome;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::VimKey;
    use crate::apply_input;
    use crate::set_cursor;
    use crate::test_support::completion_settings;

    fn vim_text(
        editor: &mut CommandEditor,
        text: &str,
    ) -> EditOutcome {
        apply_input(
            editor,
            EditorInput::Vim(VimKey::Text(text.to_owned())),
            &EditorSettings::default(),
        )
    }

    fn vim_escape(editor: &mut CommandEditor) -> EditOutcome {
        apply_input(
            editor,
            EditorInput::Vim(VimKey::Escape),
            &EditorSettings::default(),
        )
    }

    #[test]
    fn vim_i_a_and_escape_switch_between_normal_and_insert() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();

        assert_eq!(
            editor.view(&settings).cursor_style,
            CommandEditorCursorStyle::Block
        );
        assert_eq!(vim_text(&mut editor, "i"), EditOutcome::Updated);
        assert_eq!(
            editor.view(&settings).cursor_style,
            CommandEditorCursorStyle::Beam
        );
        assert_eq!(vim_text(&mut editor, "abc"), EditOutcome::Updated);
        assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
        assert_eq!(
            editor.view(&settings).cursor_style,
            CommandEditorCursorStyle::Block
        );
        assert_eq!(editor.view(&settings).cursor, "ab".len());

        assert_eq!(vim_text(&mut editor, "a"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "abcd");
    }

    #[test]
    fn vim_insert_escape_steps_left_within_the_current_line() {
        let settings = EditorSettings::default();
        for (before_cursor, enter_insert, inserted, expected_before_cursor) in [
            ("one\n", "i", "", "one\n"),
            ("one\nt", "i", "", "one\n"),
            ("one\nt", "i", "e\u{301}", "one\nt"),
            ("one\nt", "a", "", "one\nt"),
            ("one\nt", "A", "", "one\ntw"),
            ("one\ntwo\n", "i", "", "one\ntwo\n"),
        ] {
            let mut editor = CommandEditor::new();
            let text = "one\ntwo\n\nthree";
            apply_input(&mut editor, EditorInput::Insert(text.to_owned()), &settings);
            set_cursor(&mut editor, before_cursor.len());

            assert_eq!(vim_text(&mut editor, enter_insert), EditOutcome::Updated);
            assert!(editor.is_vim_insert_mode());
            if !inserted.is_empty() {
                assert_eq!(vim_text(&mut editor, inserted), EditOutcome::Updated);
            }
            let text_before_escape = editor.view(&settings).text;

            assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
            assert!(!editor.is_vim_insert_mode());
            let view = editor.view(&settings);
            assert_eq!(view.text, text_before_escape);
            assert_eq!(
                view.cursor,
                expected_before_cursor.len(),
                "{before_cursor:?} {enter_insert} {inserted:?}"
            );
            assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).cursor, expected_before_cursor.len());
        }
    }

    #[test]
    fn vim_a_appends_at_line_end_and_enters_insert() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one\ntwo".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, 1);

        assert_eq!(vim_text(&mut editor, "A"), EditOutcome::Updated);
        let view = editor.view(&settings);
        assert_eq!(view.cursor, "one".len());
        assert_eq!(view.cursor_style, CommandEditorCursorStyle::Beam);
        assert_eq!(vim_text(&mut editor, "!"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one!\ntwo");
    }

    #[test]
    fn vim_o_and_o_open_lines_and_enter_insert() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one\ntwo".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, 1);

        assert_eq!(vim_text(&mut editor, "o"), EditOutcome::Updated);
        let view = editor.view(&settings);
        assert_eq!(view.text, "one\n\ntwo");
        assert_eq!(view.cursor, "one\n".len());
        assert_eq!(view.cursor_style, CommandEditorCursorStyle::Beam);
        assert_eq!(vim_text(&mut editor, "middle"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one\nmiddle\ntwo");

        assert_eq!(vim_escape(&mut editor), EditOutcome::Updated);
        set_cursor(&mut editor, "one\nmiddle".len());
        assert_eq!(vim_text(&mut editor, "O"), EditOutcome::Updated);
        let view = editor.view(&settings);
        assert_eq!(view.text, "one\n\nmiddle\ntwo");
        assert_eq!(view.cursor, "one\n".len());
        assert_eq!(view.cursor_style, CommandEditorCursorStyle::Beam);
        assert_eq!(vim_text(&mut editor, "above"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one\nabove\nmiddle\ntwo");
    }

    #[test]
    fn vim_hjkl_move_around_multiline_text() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one\ntwo\nthree".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "one\ntwo".len());

        assert_eq!(vim_text(&mut editor, "h"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\ntw".len());
        assert_eq!(vim_text(&mut editor, "j"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\ntwo\nth".len());
        assert_eq!(vim_text(&mut editor, "k"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\ntw".len());
        assert_eq!(vim_text(&mut editor, "l"), EditOutcome::Ignored);
        assert_eq!(editor.view(&settings).cursor, "one\ntw".len());
    }

    #[test]
    fn vim_vertical_motions_stop_on_the_last_grapheme_or_an_empty_line() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        let text = "e\u{301}ab\nx\u{1f600}\n";
        apply_input(&mut editor, EditorInput::Insert(text.to_owned()), &settings);
        set_cursor(&mut editor, "e\u{301}a".len());

        assert_eq!(vim_text(&mut editor, "j"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "e\u{301}ab\nx".len());
        assert_eq!(vim_text(&mut editor, "j"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, text.len());
        assert_eq!(vim_text(&mut editor, "j"), EditOutcome::Ignored);
        assert_eq!(editor.view(&settings).cursor, text.len());
        assert_eq!(vim_text(&mut editor, "k"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "e\u{301}ab\n".len());
    }

    #[test]
    fn vim_word_motions_distinguish_punctuation_and_whitespace_words() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("foo.bar baz".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, 0);

        assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo".len());
        assert_eq!(vim_text(&mut editor, "e"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo.ba".len());
        assert_eq!(vim_text(&mut editor, "W"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo.bar ".len());
        set_cursor(&mut editor, 0);
        assert_eq!(vim_text(&mut editor, "E"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo.ba".len());

        set_cursor(&mut editor, "foo.bar baz".len());
        assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo.bar ".len());
        assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo.".len());
        assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo".len());

        set_cursor(&mut editor, "foo.bar baz".len());
        assert_eq!(vim_text(&mut editor, "B"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "foo.bar ".len());
        assert_eq!(vim_text(&mut editor, "B"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, 0);
    }

    #[test]
    fn vim_word_ends_land_on_and_operate_through_the_final_grapheme() {
        let settings = EditorSettings::default();
        let word = "ae\u{301}";
        let text = format!("{word} ok");
        for motion in ["e", "E"] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(text.clone()), &settings);
            set_cursor(&mut editor, 0);

            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).cursor, 1);
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).cursor, text.len() - 1);

            set_cursor(&mut editor, 0);
            assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.kill_buffer, word);
            assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, " ok");
        }
    }

    #[test]
    fn vim_word_end_operators_advance_when_already_at_the_end() {
        let settings = EditorSettings::default();
        let suffix = "e\u{301} ne\u{301}";
        let text = format!("a{suffix}");
        for (motion, start, selected) in [
            ("e", 1, suffix),
            ("E", 1, suffix),
            ("e", text.len() - "e\u{301}".len(), "e\u{301}"),
            ("E", text.len() - "e\u{301}".len(), "e\u{301}"),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(text.clone()), &settings);
            set_cursor(&mut editor, start);

            vim_text(&mut editor, "y");
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.kill_buffer, selected);
            vim_text(&mut editor, "d");
            assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, text[..start]);
        }
    }

    #[test]
    fn vim_word_ends_reach_trailing_blanks_after_the_last_word() {
        let settings = EditorSettings::default();
        for (text, last) in [("one   ", 5), ("one\n  ", 5), ("one   \n", 7)] {
            for motion in ["e", "E"] {
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert(text.to_owned()), &settings);
                set_cursor(&mut editor, 2);

                assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
                assert_eq!(editor.view(&settings).cursor, last);
                set_cursor(&mut editor, 2);
                vim_text(&mut editor, "y");
                assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
                assert_eq!(editor.kill_buffer, text[2..]);
                vim_text(&mut editor, "d");
                assert_eq!(vim_text(&mut editor, motion), EditOutcome::Updated);
                assert_eq!(editor.view(&settings).text, "on");
            }
        }
    }

    #[test]
    fn vim_line_start_and_end_motions_target_current_line_edges() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one\n  two three".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "one\n  two ".len());

        assert_eq!(vim_text(&mut editor, "0"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\n".len());
        assert_eq!(vim_text(&mut editor, "^"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\n  ".len());
        assert_eq!(vim_text(&mut editor, "$"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\n  two thre".len());
        assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one\n  two thre");
    }

    #[test]
    fn vim_first_nonblank_operator_preserves_a_whitespace_grapheme() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert(" \u{301}ab".into()),
            &settings,
        );
        set_cursor(&mut editor, " \u{301}a".len());

        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "^"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, " \u{301}b");
        assert_eq!(editor.view(&settings).cursor, " \u{301}".len());
    }

    #[test]
    fn vim_paragraph_and_document_motions_move_by_blank_lines_and_edges() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one\n\nthree\nfour".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, 0);

        assert_eq!(vim_text(&mut editor, "}"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\n\n".len());
        assert_eq!(vim_text(&mut editor, "G"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\n\nthree\nfou".len());
        assert_eq!(vim_text(&mut editor, "{"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, "one\n\n".len());
        assert_eq!(vim_text(&mut editor, "g"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "g"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).cursor, 0);
    }

    #[test]
    fn vim_delete_yank_and_paste_use_editor_clipboard() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("foo bar".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, 0);

        assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
        set_cursor(&mut editor, "foo ".len());
        assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "foo foo bar");
        assert_eq!(editor.view(&settings).cursor, "foo foo".len());

        set_cursor(&mut editor, 0);
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "foo bar");
        assert_eq!(vim_text(&mut editor, "p"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "ffoo oo bar");
        assert_eq!(editor.view(&settings).cursor, "ffoo".len());
    }

    #[test]
    fn vim_paste_after_stays_on_an_empty_middle_line() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(&mut editor, EditorInput::Insert("a\n\nb".into()), &settings);
        set_cursor(&mut editor, 0);

        for key in ["y", "l", "j", "p"] {
            assert_eq!(vim_text(&mut editor, key), EditOutcome::Updated);
        }
        let view = editor.view(&settings);
        assert_eq!(view.text, "a\na\nb");
        assert_eq!(view.cursor, "a\n".len());
    }

    #[test]
    fn vim_delete_after_paste_removes_the_pasted_grapheme() {
        let settings = EditorSettings::default();
        for paste in ["P", "p"] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert("a\u{301}bc".to_owned()),
                &settings,
            );
            for key in ["0", "x", paste, "x"] {
                assert_eq!(vim_text(&mut editor, key), EditOutcome::Updated);
            }
            assert_eq!(editor.view(&settings).text, "bc");
        }
    }

    #[test]
    fn vim_delete_after_clipboard_paste_in_the_middle_removes_the_pasted_grapheme() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        for (paste, last, remainder) in [("XY", 2, "aXbc"), ("a\u{301}", 1, "abc")] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert("abc".into()), &settings);
            set_cursor(&mut editor, 1);

            apply_input(&mut editor, EditorInput::Paste(paste.into()), &settings);
            let pasted = editor.view(&settings);
            assert_eq!(pasted.text, format!("a{paste}bc"));
            assert_eq!(pasted.cursor, last);

            assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, remainder);
        }
    }

    #[test]
    fn vim_delete_after_ime_commit_removes_the_final_committed_grapheme() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        let text = "界a\u{301}";

        assert_eq!(
            apply_input(&mut editor, EditorInput::Insert(text.into()), &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, text);
        assert_eq!(view.cursor, "界".len());
        assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "界");

        assert_eq!(vim_text(&mut editor, "A"), EditOutcome::Updated);
        assert!(editor.is_vim_insert_mode());
        assert_eq!(
            apply_input(&mut editor, EditorInput::Insert(text.into()), &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, format!("界{text}"));
        assert_eq!(view.cursor, view.text.len());
    }

    #[test]
    fn vim_word_operators_reach_the_end_of_the_last_word() {
        let settings = EditorSettings::default();
        for prefix in ["", "alpha "] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert(format!("{prefix}beta")),
                &settings,
            );
            set_cursor(&mut editor, prefix.len());
            vim_text(&mut editor, "y");
            assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
            assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, format!("{prefix}betabeta"));

            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert(format!("{prefix}beta")),
                &settings,
            );
            set_cursor(&mut editor, prefix.len());
            vim_text(&mut editor, "d");
            assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, prefix);
        }
    }

    #[test]
    fn vim_yy_yanks_current_line() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one\ntwo\nthree".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "one\nt".len());

        assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
        set_cursor(&mut editor, 0);
        assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "twoone\ntwo\nthree");
    }

    #[test]
    fn vim_operators_to_buffer_edges_include_whole_lines() {
        let settings = EditorSettings::default();
        for (keys, text, cursor, remaining, yanked) in [
            (&["g", "g"][..], "abc", 2, "", "abc"),
            (&["G"][..], "abc", 2, "", "abc"),
            (&["g", "g"][..], "one\ntwo\nthree", 5, "three", "one\ntwo\n"),
            (&["G"][..], "one\ntwo\nthree", 5, "one", "\ntwo\nthree"),
        ] {
            for operator in ["d", "y"] {
                let mut editor = CommandEditor::new();
                vim_text(&mut editor, "i");
                vim_text(&mut editor, text);
                vim_escape(&mut editor);
                set_cursor(&mut editor, cursor);

                assert_eq!(vim_text(&mut editor, operator), EditOutcome::Updated);
                for key in keys {
                    assert_eq!(vim_text(&mut editor, key), EditOutcome::Updated);
                }
                let view = editor.view(&settings);
                assert_eq!(editor.kill_buffer, yanked, "{operator}{keys:?}");
                if operator == "d" {
                    assert_eq!(view.text, remaining);
                } else {
                    assert_eq!((view.text.as_str(), view.cursor), (text, cursor));
                }
            }
        }
    }

    #[test]
    fn vim_u_undoes_and_redo_restores_normal_mode_edits() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one two".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "one ".len());

        assert_eq!(vim_text(&mut editor, "D"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one ");
        assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one two");
        assert_eq!(
            apply_input(&mut editor, EditorInput::Redo, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "one ");
    }

    #[test]
    fn vim_undo_puts_cursor_on_the_last_grapheme_before_delete() {
        let settings = EditorSettings::default();
        for (text, remainder, move_to_first_line) in
            [("abc", "ab", false), ("abe\u{301}\nnext", "ab\nnext", true)]
        {
            let mut editor = CommandEditor::new();
            vim_text(&mut editor, "i");
            vim_text(&mut editor, text);
            vim_escape(&mut editor);
            if move_to_first_line {
                vim_text(&mut editor, "k");
            }
            vim_text(&mut editor, "A");
            vim_text(&mut editor, "d");
            vim_escape(&mut editor);

            assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
            let view = editor.view(&settings);
            assert_eq!(view.text, text);
            assert_eq!(view.cursor, "ab".len());
            assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
            assert_eq!(editor.view(&settings).text, remainder);
        }
    }

    #[test]
    fn vim_redo_restores_a_normal_cursor_after_undo() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        vim_text(&mut editor, "i");
        vim_text(&mut editor, "ab");
        vim_escape(&mut editor);
        vim_text(&mut editor, "A");
        vim_text(&mut editor, "c");
        vim_escape(&mut editor);
        set_cursor(&mut editor, "abc".len());

        assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
        assert_eq!(
            apply_input(&mut editor, EditorInput::Redo, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "abc");
        assert_eq!(view.cursor, "ab".len());
    }

    #[test]
    fn vim_insert_undo_and_redo_preserve_the_insertion_point() {
        let settings = EditorSettings::default();
        let mut editor = CommandEditor::new();
        vim_text(&mut editor, "i");
        vim_text(&mut editor, "abc");
        vim_escape(&mut editor);
        vim_text(&mut editor, "A");
        vim_text(&mut editor, "d");

        assert_eq!(
            apply_input(&mut editor, EditorInput::Undo, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "abc");
        assert_eq!(view.cursor, "abc".len());
        assert_eq!(
            apply_input(&mut editor, EditorInput::Redo, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "abcd");
        assert_eq!(view.cursor, "abcd".len());
        assert!(editor.is_vim_insert_mode());
    }

    #[test]
    fn vim_backward_motions_work_with_delete_and_yank() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("foo.bar baz".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "foo.bar baz".len());

        assert_eq!(vim_text(&mut editor, "y"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "b"), EditOutcome::Updated);
        set_cursor(&mut editor, 0);
        assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "bazfoo.bar baz");

        set_cursor(&mut editor, "bazfoo.bar".len());
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "B"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, " baz");
    }

    #[test]
    fn vim_arrow_motion_cancels_a_pending_delete() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one two".into()),
            &settings,
        );
        set_cursor(&mut editor, 0);
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(
            apply_input(&mut editor, EditorInput::Vim(VimKey::ArrowRight), &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.cursor, 1);
        assert_eq!(vim_text(&mut editor, "w"), EditOutcome::Updated);
        assert_eq!(editor.cursor, 4);
        assert_eq!(editor.view(&settings).text, "one two");
    }

    #[test]
    fn vim_d_d_and_capital_d_use_different_ranges() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one two\nthree".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "one ".len());

        assert_eq!(vim_text(&mut editor, "D"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one \nthree");
        assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one two\nthree");
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "three");
        assert_eq!(vim_text(&mut editor, "u"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one two\nthree");
    }

    #[test]
    fn vim_x_deletes_grapheme_under_cursor() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("ab👍cd".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "ab".len());

        assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Updated);
        let view = editor.view(&settings);
        assert_eq!(view.text, "abcd");
        assert_eq!(view.cursor, "ab".len());
        assert_eq!(vim_text(&mut editor, "P"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "ab👍cd");
    }

    #[test]
    fn vim_x_ignores_empty_buffer() {
        let mut editor = CommandEditor::new();

        assert_eq!(vim_text(&mut editor, "x"), EditOutcome::Ignored);
    }

    #[test]
    fn vim_horizontal_motions_and_deletes_respect_line_boundaries() {
        let settings = EditorSettings::default();
        let text = "one\ntwo\n\n👍";
        for (cursor, delete, key) in [
            ("one\n".len(), false, "h"),
            ("one\n".len(), true, "h"),
            ("one\ntwo\n".len(), false, "l"),
            ("one\ntwo\n".len(), true, "l"),
            ("one\ntwo\n".len(), false, "x"),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(text.into()), &settings);
            set_cursor(&mut editor, cursor);

            if delete {
                assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
            }
            assert_eq!(vim_text(&mut editor, key), EditOutcome::Ignored);
            let view = editor.view(&settings);
            assert_eq!(view.text, text);
            assert_eq!(view.cursor, cursor);
        }
    }

    #[test]
    fn vim_dl_at_the_last_grapheme_leaves_the_line_break() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        apply_input(
            &mut editor,
            EditorInput::Insert("one👍\ntwo".into()),
            &settings,
        );
        set_cursor(&mut editor, "one".len());

        assert_eq!(vim_text(&mut editor, "d"), EditOutcome::Updated);
        assert_eq!(vim_text(&mut editor, "l"), EditOutcome::Updated);
        assert_eq!(editor.view(&settings).text, "one\ntwo");
    }

    #[test]
    fn vim_tab_ignores_normal_mode_and_completes_only_in_insert_mode() {
        let settings = completion_settings(&["shellword"]);
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("shellw".into()), &settings);
        assert_eq!(
            apply_input(&mut editor, EditorInput::Vim(VimKey::Tab), &settings),
            EditOutcome::Ignored
        );
        assert_eq!(editor.view(&settings).text, "shellw");
        apply_input(
            &mut editor,
            EditorInput::Vim(VimKey::Text("a".into())),
            &settings,
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::Vim(VimKey::Tab), &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "shellword");
        assert_eq!(
            apply_input(&mut editor, EditorInput::Vim(VimKey::Tab), &settings),
            EditOutcome::NoCompletion
        );
    }
}

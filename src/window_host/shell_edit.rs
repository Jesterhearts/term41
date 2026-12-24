use std::ops::Range;

use pty_pipe41::EditKeyRun;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ShellEditError {
    RequiresShell,
    Invalid(&'static str),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ShellEdit {
    pub(super) bytes: Vec<u8>,
    pub(super) insertion: Range<usize>,
    pub(super) bracketed_insertion: bool,
    pub(super) key_runs: Vec<EditKeyRun>,
}

impl ShellEdit {
    pub(super) fn inserts_fish_abbreviation_separator(&self) -> bool {
        // Fish's standard insertion bindings run expand-abbr after these
        // characters.
        !self.bracketed_insertion
            && self.bytes[self.insertion.clone()]
                .iter()
                .any(|byte| matches!(byte, b' ' | b';' | b'|' | b'&' | b'<' | b'>' | b')'))
    }

    pub(super) fn stop_after_insertion(&mut self) {
        self.bytes.truncate(self.insertion.end);
        self.key_runs
            .retain(|run| run.range.end <= self.insertion.end);
    }

    fn repeat_key(
        &mut self,
        key: &[u8],
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        let start = self.bytes.len();
        for _ in 0..count {
            self.bytes.extend_from_slice(key);
        }
        self.key_runs.push(EditKeyRun {
            range: start..self.bytes.len(),
            key_len: key.len(),
        });
    }
}

#[derive(Clone, Copy)]
pub(super) enum InsertionMode {
    Plain,
    Bracketed,
    BracketedNewline,
}

impl InsertionMode {
    fn brackets(
        self,
        text: &str,
    ) -> bool {
        match self {
            Self::Plain => false,
            Self::Bracketed => !text.is_empty(),
            Self::BracketedNewline => text == "\n",
        }
    }
}

/// Translate a buffer transform into the shell's ordinary editing keys.
pub(super) fn shell_edit_bytes(
    before: &str,
    before_cursor: usize,
    after: &str,
    after_cursor: usize,
    insertion_mode: InsertionMode,
    app_cursor: bool,
) -> Result<ShellEdit, ShellEditError> {
    if !before.is_char_boundary(before_cursor) || !after.is_char_boundary(after_cursor) {
        return Err(ShellEditError::Invalid("invalid cursor boundary"));
    }
    if commands41::has_unsupported_shell_controls(after) {
        return Err(ShellEditError::Invalid(
            "control characters cannot be inserted into shell input",
        ));
    }
    let mut edit = ShellEdit::default();
    if before == after {
        if before_cursor != after_cursor && !has_portable_editing_units(before) {
            return Err(ShellEditError::RequiresShell);
        }
        move_cursor(&mut edit, before_cursor, after_cursor, app_cursor);
        return Ok(edit);
    }
    if after_cursor >= before_cursor
        && after.get(..before_cursor) == Some(&before[..before_cursor])
        && after[after_cursor..] == before[before_cursor..]
    {
        let inserted = &after[before_cursor..after_cursor];
        edit.bracketed_insertion = insertion_mode.brackets(inserted);
        edit.insertion = insert_text(&mut edit.bytes, inserted, edit.bracketed_insertion)?;
        return Ok(edit);
    }
    let prefix = before
        .graphemes(true)
        .zip(after.graphemes(true))
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len())
        .sum::<usize>();
    let suffix = before[prefix..]
        .graphemes(true)
        .rev()
        .zip(after[prefix..].graphemes(true).rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len())
        .sum::<usize>();
    let removed = &before[prefix..before.len() - suffix];
    let inserted = &after[prefix..after.len() - suffix];
    let removed_end = before.len() - suffix;
    let inserted_end = after.len() - suffix;
    // Different shells move and delete by different units for Unicode, and
    // movement across lines depends on the shell's redraw and prompt.
    if ((before_cursor != removed_end || !removed.is_empty())
        && !has_portable_editing_units(before))
        || (inserted_end != after_cursor && !has_portable_editing_units(after))
    {
        return Err(ShellEditError::RequiresShell);
    }
    move_cursor(&mut edit, before_cursor, removed_end, app_cursor);
    // Backspace is available in standard Emacs keymaps, including Zsh
    // installations that do not bind the terminal's forward Delete key.
    edit.bytes.resize(edit.bytes.len() + removed.len(), b'\x7f');
    edit.bracketed_insertion = insertion_mode.brackets(inserted);
    edit.insertion = insert_text(&mut edit.bytes, inserted, edit.bracketed_insertion)?;
    move_cursor(&mut edit, inserted_end, after_cursor, app_cursor);
    Ok(edit)
}

pub(super) fn bash_replace_buffer(
    text: &str,
    cursor: usize,
) -> Result<(ShellEdit, Range<usize>), ShellEditError> {
    if !text.is_char_boundary(cursor) {
        return Err(ShellEditError::Invalid("invalid cursor boundary"));
    }
    if commands41::has_unsupported_shell_controls(text) {
        return Err(ShellEditError::Invalid(
            "control characters cannot be inserted into shell input",
        ));
    }
    let mut edit = ShellEdit {
        bytes: b"\x01\x0b".to_vec(),
        ..ShellEdit::default()
    };
    edit.insertion = insert_text(&mut edit.bytes, &text[..cursor], true)?;
    let suffix = insert_text(&mut edit.bytes, &text[cursor..], true)?;
    edit.bracketed_insertion = !edit.insertion.is_empty();
    if cursor != text.len() {
        edit.repeat_key(b"\x18\x18", 1);
    }
    Ok((edit, suffix))
}

pub(super) fn paste_with_unmoved_shell_cursor(
    before: &str,
    before_cursor: usize,
    after: &str,
    vim_cursor: usize,
    insertion_mode: InsertionMode,
    app_cursor: bool,
) -> Result<(ShellEdit, usize), ShellEditError> {
    // Some shells cannot safely move back over the last pasted grapheme.
    // Preserve a pure insertion by leaving the cursor where the paste ends.
    let suffix = &before[before_cursor..];
    let Some(prefix) = after.strip_suffix(suffix) else {
        return Err(ShellEditError::RequiresShell);
    };
    let end = prefix.len();
    let is_last_inserted_grapheme = prefix.get(vim_cursor..).is_some_and(|tail| {
        tail.graphemes(true)
            .next()
            .is_some_and(|grapheme| grapheme.len() == tail.len())
    });
    if !prefix.starts_with(&before[..before_cursor]) || !is_last_inserted_grapheme {
        return Err(ShellEditError::RequiresShell);
    }
    shell_edit_bytes(
        before,
        before_cursor,
        after,
        end,
        insertion_mode,
        app_cursor,
    )
    .map(|edit| (edit, end))
}

fn insert_text(
    bytes: &mut Vec<u8>,
    text: &str,
    bracketed_paste: bool,
) -> Result<Range<usize>, ShellEditError> {
    let start = bytes.len();
    if text.is_empty() {
        return Ok(start..start);
    }
    // Without bracketed paste, newline and tab can submit or complete input.
    if !bracketed_paste && has_multiline_or_tab(text) {
        return Err(ShellEditError::Invalid(
            "Multiline input and literal tabs require shell bracketed paste",
        ));
    }
    if bracketed_paste {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    bytes.extend_from_slice(text.as_bytes());
    if bracketed_paste {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    Ok(start..bytes.len())
}

pub(super) fn can_replay_bash_multiline(
    shell: Option<hooks41::Shell>,
    bracketed_paste: bool,
    bash_multiline_replay: bool,
) -> bool {
    shell == Some(hooks41::Shell::Bash) && bracketed_paste && bash_multiline_replay
}

pub(super) fn has_multiline_or_tab(text: &str) -> bool {
    text.contains(['\n', '\t'])
}

fn has_portable_editing_units(text: &str) -> bool {
    text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
}

fn move_cursor(
    edit: &mut ShellEdit,
    from: usize,
    to: usize,
    app_cursor: bool,
) {
    let key = match (from > to, app_cursor) {
        (true, false) => b"\x1b[D",
        (true, true) => b"\x1bOD",
        (false, false) => b"\x1b[C",
        (false, true) => b"\x1bOC",
    };
    edit.repeat_key(key, from.abs_diff(to));
}

#[cfg(test)]
mod tests {
    use commands41::CommandEditor;
    use commands41::EditorSettings;
    use commands41::apply_input;

    use super::InsertionMode::*;
    use super::*;
    use crate::window_host::command_editor::editor_paste_input;

    #[test]
    fn motion_deletion_and_paste_use_shell_keys() {
        assert_eq!(
            shell_edit_bytes("abc", 3, "abc", 1, Bracketed, false)
                .unwrap()
                .bytes,
            b"\x1b[D\x1b[D"
        );
        assert_eq!(
            shell_edit_bytes("echo old", 8, "echo new", 8, Bracketed, false)
                .unwrap()
                .bytes,
            b"\x7f\x7f\x7f\x1b[200~new\x1b[201~"
        );
        assert_eq!(
            shell_edit_bytes("abc", 1, "ac", 1, Bracketed, true)
                .unwrap()
                .bytes,
            b"\x1bOC\x7f"
        );
    }

    #[test]
    fn replacement_identifies_only_the_insertion_as_paste() {
        let edit = shell_edit_bytes("abcde", 1, "aXYe", 2, Bracketed, true).unwrap();
        assert_eq!(
            &edit.bytes[..edit.insertion.start],
            b"\x1bOC\x1bOC\x1bOC\x7f\x7f\x7f"
        );
        assert_eq!(&edit.bytes[edit.insertion.clone()], b"\x1b[200~XY\x1b[201~");
        assert_eq!(&edit.bytes[edit.insertion.end..], b"\x1bOD");
        assert_eq!(
            edit.key_runs,
            [
                EditKeyRun {
                    range: 0..9,
                    key_len: 3
                },
                EditKeyRun {
                    range: edit.insertion.end..edit.bytes.len(),
                    key_len: 3
                },
            ]
        );
    }

    #[test]
    fn fish_handoff_preserves_prefix_keys_but_lets_fish_position_its_cursor() {
        let mut edit = shell_edit_bytes("llXYZ", 2, "ll ;", 3, Plain, false).unwrap();
        assert!(edit.inserts_fish_abbreviation_separator());
        edit.stop_after_insertion();
        assert_eq!(edit.bytes, b"\x1b[C\x1b[C\x1b[C\x7f\x7f\x7f ;");
        assert_eq!(
            edit.key_runs,
            [EditKeyRun {
                range: 0..9,
                key_len: 3,
            }]
        );
        let edit = shell_edit_bytes("ll", 2, "ll ", 3, Bracketed, false).unwrap();
        assert!(!edit.inserts_fish_abbreviation_separator());
        assert_eq!(edit.bytes, b"\x1b[200~ \x1b[201~");
    }

    #[test]
    fn bash_replay_marks_cursor_restore_as_one_key() {
        for (text, cursor, prefix) in [
            ("a\nb", 1, &b"\x1b[200~a\x1b[201~"[..]),
            ("\nb", 0, &b""[..]),
        ] {
            let (edit, suffix) = bash_replace_buffer(text, cursor).unwrap();
            assert_eq!(&edit.bytes[..edit.insertion.start], b"\x01\x0b");
            assert_eq!(&edit.bytes[edit.insertion], prefix);
            assert_eq!(&edit.bytes[suffix.clone()], b"\x1b[200~\nb\x1b[201~");
            assert_eq!(&edit.bytes[suffix.end..], b"\x18\x18");
            assert_eq!(
                edit.key_runs,
                [EditKeyRun {
                    range: suffix.end..edit.bytes.len(),
                    key_len: 2
                }]
            );
        }
    }

    #[test]
    fn appending_unicode_does_not_replay_the_grapheme_it_joins() {
        let accent = "\u{301}";
        for suffix in ["", "Z"] {
            let before = format!("a{suffix}");
            let after = format!("a{accent}{suffix}");
            assert_eq!(
                shell_edit_bytes(&before, 1, &after, 1 + accent.len(), Bracketed, false)
                    .unwrap()
                    .bytes,
                format!("\x1b[200~{accent}\x1b[201~").as_bytes()
            );
        }
    }

    #[test]
    fn shell_dependent_motion_and_deletion_are_not_replayed() {
        for text in ["a\u{301}", "\u{1f469}\u{200d}\u{1f4bb}", "a\nb"] {
            assert_eq!(
                shell_edit_bytes(text, text.len(), text, 0, Bracketed, false),
                Err(ShellEditError::RequiresShell)
            );
            assert_eq!(
                shell_edit_bytes(text, text.len(), "", 0, Bracketed, false),
                Err(ShellEditError::RequiresShell)
            );
        }
    }

    #[test]
    fn multiline_edits_require_bracketed_paste() {
        let text = "echo one\n\techo two\n";
        assert_eq!(
            shell_edit_bytes("", 0, text, text.len(), Bracketed, false)
                .unwrap()
                .bytes,
            b"\x1b[200~echo one\n\techo two\n\x1b[201~"
        );
        for text in ["a\nb", "a\tb"] {
            assert!(shell_edit_bytes("", 0, text, text.len(), Plain, false).is_err());
        }
    }

    #[test]
    fn pasted_crlf_reaches_the_shell_as_literal_newlines() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();
        let input = editor_paste_input("echo one\r\necho two\r\n".into());
        apply_input(&mut editor, input, &settings);
        let view = editor.view(&settings);

        assert_eq!(
            shell_edit_bytes("", 0, &view.text, view.cursor, Bracketed, false)
                .unwrap()
                .bytes,
            b"\x1b[200~echo one\necho two\n\x1b[201~"
        );
    }

    #[test]
    fn unicode_vim_paste_still_sends_text_without_assuming_shell_cursor_units() {
        let settings = EditorSettings {
            vim_mode: true,
            ..EditorSettings::default()
        };
        let text = "a\u{301}";
        for (before, before_cursor) in [("", 0), ("abc", 1)] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                commands41::EditorInput::Insert(before.into()),
                &settings,
            );
            commands41::set_cursor(&mut editor, before_cursor);
            apply_input(&mut editor, editor_paste_input(text.into()), &settings);
            let view = editor.view(&settings);
            assert_eq!(view.cursor, before_cursor);
            assert_eq!(
                shell_edit_bytes(
                    before,
                    before_cursor,
                    &view.text,
                    view.cursor,
                    Bracketed,
                    false
                ),
                Err(ShellEditError::RequiresShell)
            );
            let (edit, cursor) = paste_with_unmoved_shell_cursor(
                before,
                before_cursor,
                &view.text,
                view.cursor,
                Bracketed,
                false,
            )
            .unwrap();
            assert_eq!(edit.bytes, format!("\x1b[200~{text}\x1b[201~").as_bytes());
            assert_eq!(cursor, before_cursor + text.len());
        }
    }

    #[test]
    fn controls_cannot_break_out_of_bracketed_paste() {
        for text in ["\x1b[201~\n", "\u{009b}201~\n", "a\rb"] {
            assert!(shell_edit_bytes("", 0, text, text.len(), Bracketed, false).is_err());
            assert!(bash_replace_buffer(text, text.len()).is_err());
        }
    }
}

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ShellEditError {
    RequiresShell,
    Invalid(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ShellEdit {
    pub(super) bytes: Vec<u8>,
    pub(super) insertion: Range<usize>,
}

/// Translate a buffer transform into the shell's ordinary editing keys.
pub(super) fn shell_edit_bytes(
    before: &str,
    before_cursor: usize,
    after: &str,
    after_cursor: usize,
    bracketed_paste: bool,
    app_cursor: bool,
) -> Result<ShellEdit, ShellEditError> {
    if !before.is_char_boundary(before_cursor) || !after.is_char_boundary(after_cursor) {
        return Err(ShellEditError::Invalid("invalid cursor boundary"));
    }
    if after
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err(ShellEditError::Invalid(
            "control characters cannot be inserted into shell input",
        ));
    }
    if before == after {
        if before_cursor != after_cursor && !has_portable_editing_units(before) {
            return Err(ShellEditError::RequiresShell);
        }
        let mut bytes = Vec::new();
        move_cursor(&mut bytes, before_cursor, after_cursor, app_cursor);
        return Ok(ShellEdit {
            bytes,
            insertion: 0..0,
        });
    }
    if after_cursor >= before_cursor
        && after.get(..before_cursor) == Some(&before[..before_cursor])
        && after[after_cursor..] == before[before_cursor..]
    {
        let mut bytes = Vec::new();
        let insertion = insert_text(
            &mut bytes,
            &after[before_cursor..after_cursor],
            bracketed_paste,
        )?;
        return Ok(ShellEdit { bytes, insertion });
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
    let mut bytes = Vec::new();
    move_cursor(&mut bytes, before_cursor, removed_end, app_cursor);
    // Backspace is available in standard Emacs keymaps, including Zsh
    // installations that do not bind the terminal's forward Delete key.
    bytes.resize(bytes.len() + removed.len(), b'\x7f');
    let insertion = insert_text(&mut bytes, inserted, bracketed_paste)?;
    move_cursor(&mut bytes, inserted_end, after_cursor, app_cursor);
    Ok(ShellEdit { bytes, insertion })
}

pub(super) fn bash_replace_buffer(
    text: &str,
    cursor: usize,
) -> Result<(ShellEdit, Range<usize>), ShellEditError> {
    if !text.is_char_boundary(cursor) {
        return Err(ShellEditError::Invalid("invalid cursor boundary"));
    }
    if text
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err(ShellEditError::Invalid(
            "control characters cannot be inserted into shell input",
        ));
    }
    let mut bytes = b"\x01\x0b".to_vec();
    let insertion = insert_text(&mut bytes, &text[..cursor], true)?;
    let suffix = insert_text(&mut bytes, &text[cursor..], true)?;
    if cursor != text.len() {
        bytes.extend_from_slice(b"\x18\x18");
    }
    Ok((ShellEdit { bytes, insertion }, suffix))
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
    if !bracketed_paste && text.contains(['\n', '\t']) {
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

fn has_portable_editing_units(text: &str) -> bool {
    text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
}

fn move_cursor(
    bytes: &mut Vec<u8>,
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
    for _ in 0..from.abs_diff(to) {
        bytes.extend_from_slice(key);
    }
}

#[cfg(test)]
mod tests {
    use commands41::CommandEditor;
    use commands41::EditorSettings;
    use commands41::apply_input;

    use super::*;
    use crate::window_host::command_editor::editor_paste_input;

    #[test]
    fn motion_deletion_and_paste_use_shell_keys() {
        assert_eq!(
            shell_edit_bytes("abc", 3, "abc", 1, true, false)
                .unwrap()
                .bytes,
            b"\x1b[D\x1b[D"
        );
        assert_eq!(
            shell_edit_bytes("echo old", 8, "echo new", 8, true, false)
                .unwrap()
                .bytes,
            b"\x7f\x7f\x7f\x1b[200~new\x1b[201~"
        );
        assert_eq!(
            shell_edit_bytes("abc", 1, "ac", 1, true, true)
                .unwrap()
                .bytes,
            b"\x1bOC\x7f"
        );
    }

    #[test]
    fn replacement_identifies_only_the_insertion_as_paste() {
        let edit = shell_edit_bytes("abcde", 1, "aXYe", 2, true, true).unwrap();
        assert_eq!(
            &edit.bytes[..edit.insertion.start],
            b"\x1bOC\x1bOC\x1bOC\x7f\x7f\x7f"
        );
        assert_eq!(&edit.bytes[edit.insertion.clone()], b"\x1b[200~XY\x1b[201~");
        assert_eq!(&edit.bytes[edit.insertion.end..], b"\x1bOD");
    }

    #[test]
    fn appending_unicode_does_not_replay_the_grapheme_it_joins() {
        let accent = "\u{301}";
        for suffix in ["", "Z"] {
            let before = format!("a{suffix}");
            let after = format!("a{accent}{suffix}");
            assert_eq!(
                shell_edit_bytes(&before, 1, &after, 1 + accent.len(), true, false)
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
                shell_edit_bytes(text, text.len(), text, 0, true, false),
                Err(ShellEditError::RequiresShell)
            );
            assert_eq!(
                shell_edit_bytes(text, text.len(), "", 0, true, false),
                Err(ShellEditError::RequiresShell)
            );
        }
    }

    #[test]
    fn multiline_edits_require_bracketed_paste() {
        let text = "echo one\n\techo two\n";
        assert_eq!(
            shell_edit_bytes("", 0, text, text.len(), true, false)
                .unwrap()
                .bytes,
            b"\x1b[200~echo one\n\techo two\n\x1b[201~"
        );
        for text in ["a\nb", "a\tb"] {
            assert!(shell_edit_bytes("", 0, text, text.len(), false, false).is_err());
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
            shell_edit_bytes("", 0, &view.text, view.cursor, true, false)
                .unwrap()
                .bytes,
            b"\x1b[200~echo one\necho two\n\x1b[201~"
        );
    }

    #[test]
    fn controls_cannot_break_out_of_bracketed_paste() {
        for text in ["\x1b[201~\n", "\u{009b}201~\n", "a\rb"] {
            assert!(shell_edit_bytes("", 0, text, text.len(), true, false).is_err());
            assert!(bash_replace_buffer(text, text.len()).is_err());
        }
    }
}

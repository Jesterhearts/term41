use unicode_segmentation::UnicodeSegmentation;

/// Translate a buffer transform into the shell's ordinary editing keys.
pub(super) fn shell_edit_bytes(
    before: &str,
    before_cursor: usize,
    after: &str,
    after_cursor: usize,
    bracketed_paste: bool,
    app_cursor: bool,
) -> Result<Vec<u8>, &'static str> {
    if !before.is_char_boundary(before_cursor) || !after.is_char_boundary(after_cursor) {
        return Err("invalid cursor boundary");
    }
    if after
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err("control characters cannot be inserted into shell input");
    }
    if before == after {
        let mut bytes = Vec::new();
        move_cursor(&mut bytes, before, before_cursor, after_cursor, app_cursor);
        return Ok(bytes);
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
    // Without bracketed paste, the shell can treat a newline as Enter
    // and a tab as completion rather than inserting them into the buffer.
    if !bracketed_paste && inserted.contains(['\n', '\t']) {
        return Err("Multiline input and literal tabs require shell bracketed paste");
    }
    let mut bytes = Vec::new();
    move_cursor(&mut bytes, before, before_cursor, prefix, app_cursor);
    for _ in 0..shell_character_count(removed) {
        bytes.extend_from_slice(b"\x1b[3~");
    }
    if !inserted.is_empty() {
        if bracketed_paste {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(inserted.as_bytes());
        if bracketed_paste {
            bytes.extend_from_slice(b"\x1b[201~");
        }
    }
    move_cursor(
        &mut bytes,
        after,
        after.len() - suffix,
        after_cursor,
        app_cursor,
    );
    Ok(bytes)
}

fn move_cursor(
    bytes: &mut Vec<u8>,
    text: &str,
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
    for _ in 0..shell_character_count(&text[from.min(to)..from.max(to)]) {
        bytes.extend_from_slice(key);
    }
}

fn shell_character_count(text: &str) -> usize {
    // Readline moves over base characters with their zero-width marks. A
    // terminal grapheme such as a ZWJ emoji can contain several such units.
    text.chars()
        .enumerate()
        .filter(|(index, ch)| *index == 0 || unicode_width::UnicodeWidthChar::width(*ch) != Some(0))
        .count()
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
            shell_edit_bytes("abc", 3, "abc", 1, true, false).unwrap(),
            b"\x1b[D\x1b[D"
        );
        assert_eq!(
            shell_edit_bytes("echo old", 8, "echo new", 8, true, false).unwrap(),
            b"\x1b[D\x1b[D\x1b[D\x1b[3~\x1b[3~\x1b[3~\x1b[200~new\x1b[201~"
        );
        assert_eq!(
            shell_edit_bytes("abc", 1, "ac", 1, true, true).unwrap(),
            b"\x1b[3~"
        );
    }

    #[test]
    fn multiline_edits_require_bracketed_paste() {
        let text = "echo one\n\techo two\n";
        assert_eq!(
            shell_edit_bytes("", 0, text, text.len(), true, false).unwrap(),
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
            shell_edit_bytes("", 0, &view.text, view.cursor, true, false).unwrap(),
            b"\x1b[200~echo one\necho two\n\x1b[201~"
        );
    }

    #[test]
    fn controls_cannot_break_out_of_bracketed_paste() {
        for text in ["\x1b[201~\n", "\u{009b}201~\n", "a\rb"] {
            assert!(shell_edit_bytes("", 0, text, text.len(), true, false).is_err());
        }
    }
}

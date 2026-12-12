use crate::PathCompletionSyntax;
use crate::syntax::is_command_separator_char;
use crate::syntax::is_operator_char;

pub(crate) fn powershell_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}'..='\u{201b}')
}

pub(crate) fn double_quoted_char_needs_escape(
    ch: char,
    escape_character: char,
) -> bool {
    ch == '"'
        || ch == '$'
        || ch == escape_character
        || (escape_character == '`' && matches!(ch, '\u{201c}'..='\u{201f}'))
        || (escape_character == '\\' && ch == '`')
}

pub(crate) fn double_quoted_escape_consumes(
    next: char,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    match (syntax, escape_character) {
        (PathCompletionSyntax::Nushell, _) => matches!(next, '\\' | '"'),
        (_, '\\') => next == '\n' || double_quoted_char_needs_escape(next, escape_character),
        _ => true,
    }
}

pub(crate) fn current_completion_word(
    buffer: &str,
    cursor: usize,
    escape_character: char,
) -> Option<(usize, &str)> {
    if cursor > buffer.len() || !buffer.is_char_boundary(cursor) {
        return None;
    }
    let scan = scan_completion_word(buffer, cursor, escape_character);
    if !cursor_at_completion_word_end(buffer, cursor, scan, escape_character) {
        return None;
    }
    let start = scan.start;
    Some((start, &buffer[start..cursor]))
}

#[derive(Debug, Default, Clone, Copy)]
struct CompletionWordScan {
    start: usize,
    quote: Option<char>,
    escaping_next: bool,
}

impl CompletionWordScan {
    fn consume(
        &mut self,
        ch: char,
        escape_character: char,
    ) -> bool {
        if self.escaping_next {
            self.escaping_next = false;
            return false;
        }
        match self.quote {
            Some('"') if ch == escape_character => self.escaping_next = true,
            Some(quote) if ch == quote => self.quote = None,
            Some(_) => {}
            None if ch == escape_character => self.escaping_next = true,
            None if matches!(ch, '\'' | '"') => self.quote = Some(ch),
            None if shell_whitespace(ch, escape_character) || is_operator_char(ch) => return true,
            None => {}
        }
        false
    }
}

pub(crate) fn first_shell_word(
    command: &str,
    escape_character: char,
) -> Option<&str> {
    let command = command.trim_start_matches(|ch| shell_whitespace(ch, escape_character));
    let mut scan = CompletionWordScan::default();
    let end = command
        .char_indices()
        .find_map(|(index, ch)| scan.consume(ch, escape_character).then_some(index))
        .unwrap_or(command.len());
    (end > 0 && scan.quote.is_none() && !scan.escaping_next).then(|| &command[..end])
}

fn scan_completion_word(
    buffer: &str,
    cursor: usize,
    escape_character: char,
) -> CompletionWordScan {
    let mut scan = CompletionWordScan::default();
    for (idx, ch) in buffer[..cursor].char_indices() {
        if scan.consume(ch, escape_character) {
            scan.start = idx + ch.len_utf8();
        }
    }
    scan
}

fn cursor_at_completion_word_end(
    buffer: &str,
    cursor: usize,
    scan: CompletionWordScan,
    escape_character: char,
) -> bool {
    let Some(ch) = buffer[cursor..].chars().next() else {
        return true;
    };
    if scan.escaping_next {
        return false;
    }
    match scan.quote {
        Some('\'') => ch == '\'',
        Some('"') => ch == '"',
        Some(_) => false,
        None => shell_whitespace(ch, escape_character) || is_operator_char(ch),
    }
}

pub(crate) fn shell_segment_words_before(
    buffer: &str,
    word_start: usize,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Vec<String> {
    let Some(prefix) = buffer.get(..word_start) else {
        return Vec::new();
    };
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;

    let skip_assignments = escape_character == '\\' && syntax == PathCompletionSyntax::ShellEscapes;
    let mut raw_start = 0;
    let mut chars = prefix.char_indices().peekable();
    while let Some((offset, ch)) = chars.next() {
        if escaped {
            if ch != '\n' {
                word.push(ch);
            }
            escaped = false;
            continue;
        }

        match quote {
            Some('\'') => {
                if escape_character == '`'
                    && powershell_single_quote(ch)
                    && chars
                        .peek()
                        .is_some_and(|&(_, next)| powershell_single_quote(next))
                {
                    chars.next();
                    word.push(ch);
                } else if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            }
            Some('"') => {
                if ch == escape_character
                    && chars.peek().is_some_and(|&(_, next)| {
                        double_quoted_escape_consumes(next, escape_character, syntax)
                    })
                {
                    escaped = true;
                } else if ch == '"' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            }
            Some(_) => {}
            None => {
                if ch == escape_character {
                    escaped = true;
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch == '\n' || is_command_separator_char(ch) {
                    word.clear();
                    words.clear();
                    raw_start = offset + ch.len_utf8();
                } else if shell_whitespace(ch, escape_character) {
                    push_shell_word(
                        &mut words,
                        &mut word,
                        &prefix[raw_start..offset],
                        skip_assignments,
                    );
                    raw_start = offset + ch.len_utf8();
                } else if is_operator_char(ch) {
                    push_shell_word(
                        &mut words,
                        &mut word,
                        &prefix[raw_start..offset],
                        skip_assignments,
                    );
                    words.push(ch.to_string());
                    raw_start = offset + ch.len_utf8();
                } else {
                    word.push(ch);
                }
            }
        }
    }
    push_shell_word(
        &mut words,
        &mut word,
        &prefix[raw_start..],
        skip_assignments,
    );
    words
}

fn push_shell_word(
    words: &mut Vec<String>,
    word: &mut String,
    raw_word: &str,
    skip_assignments: bool,
) {
    if skip_assignments && words.is_empty() && is_shell_assignment(raw_word) {
        word.clear();
    } else if !word.is_empty() || raw_word.starts_with(['\'', '"']) {
        words.push(std::mem::take(word));
    }
}

fn is_shell_assignment(raw_word: &str) -> bool {
    let Some((name, _)) = raw_word.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn shell_whitespace(
    ch: char,
    escape_character: char,
) -> bool {
    if escape_character == '`' {
        ch.is_whitespace()
    } else {
        matches!(ch, ' ' | '\t' | '\n')
    }
}

pub(crate) fn is_path_separator(ch: char) -> bool {
    ch == '/' || cfg!(windows) && ch == '\\'
}

#[cfg(test)]
mod tests {
    use super::PathCompletionSyntax;
    use super::shell_segment_words_before;

    #[test]
    fn only_a_bare_newline_starts_another_command() {
        for (prefix, expected) in [
            ("echo first\n", true),
            ("echo 'first\n' ", false),
            ("echo first \\\n", false),
        ] {
            assert_eq!(
                shell_segment_words_before(
                    prefix,
                    prefix.len(),
                    '\\',
                    PathCompletionSyntax::ShellEscapes,
                )
                .is_empty(),
                expected
            );
        }
    }
}

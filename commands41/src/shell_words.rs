use crate::ShellSyntax;
use crate::shell_lexer::ShellLexer;
use crate::shell_lexer::SpanKind;
use crate::shell_lexer::is_command_separator_char;
use crate::shell_lexer::is_operator_char;
use crate::shell_lexer::quoted_escape;
use crate::shell_lexer::shell_assignment_value;

pub(crate) struct CompletionWord<'a> {
    pub(crate) start: usize,
    pub(crate) prefix: &'a str,
    pub(crate) closing_quote: Option<char>,
}

pub(crate) fn current_completion_word(
    buffer: &str,
    cursor: usize,
    syntax: ShellSyntax,
) -> Option<CompletionWord<'_>> {
    let prefix = buffer.get(..cursor)?;
    let mut lexer = ShellLexer::new(prefix, syntax);
    for _ in lexer.by_ref() {}
    if lexer.in_comment() {
        return None;
    }
    let mut suffix = buffer[cursor..].chars();
    let boundary = |ch| syntax.is_whitespace(ch) || is_operator_char(ch);
    let closing_quote = if let Some(ch) = suffix.next() {
        if lexer.dangling_escape() || (lexer.in_parameter() && lexer.quote().is_none()) {
            return None;
        }
        match lexer.quote() {
            Some(quote) if syntax.closes_quote(quote, ch) && suffix.next().is_none_or(boundary) => {
                Some(ch)
            }
            None if boundary(ch) => None,
            _ => return None,
        }
    } else {
        None
    };
    let start = lexer.word_start().unwrap_or(cursor);
    Some(CompletionWord {
        start,
        prefix: &buffer[start..cursor],
        closing_quote,
    })
}

pub(crate) fn first_shell_word(
    command: &str,
    syntax: ShellSyntax,
) -> Option<&str> {
    first_word(command, syntax, false)
}

/// Find the command in the first shell segment, keeping its original spelling.
pub(crate) fn first_command_word(
    command: &str,
    syntax: ShellSyntax,
) -> Option<&str> {
    first_word(command, syntax, true)
}

fn first_word(
    command: &str,
    syntax: ShellSyntax,
    skip_prefix: bool,
) -> Option<&str> {
    let mut lexer = ShellLexer::new(command, syntax);
    let mut redirect_target = false;
    let mut saw_prefix = false;
    while let Some(span) = lexer.next() {
        if lexer.depth() != 0 || span.kind == SpanKind::SubstEnd {
            continue;
        }
        let text = &command[span.range.clone()];
        let redirect = skip_prefix
            && matches!(
                span.kind,
                SpanKind::Operator {
                    is_redirection: true
                }
            );
        match span.kind {
            SpanKind::Whitespace | SpanKind::Comment | SpanKind::Operator { .. } => {
                if let Some(start) = span.word_start {
                    let word = &command[start..span.range.start];
                    if !redirect_target
                        && !(skip_prefix && shell_assignment_value(word, syntax).is_some())
                        && !(redirect && is_redirect_fd(text, word))
                    {
                        return Some(word);
                    }
                    redirect_target = false;
                    saw_prefix = true;
                }
                if redirect {
                    redirect_target = true;
                } else if span.kind != SpanKind::Whitespace
                    || ((redirect_target || saw_prefix) && text.contains('\n'))
                {
                    return None;
                }
            }
            _ => {}
        }
    }
    let word = &command[lexer.word_start()?..];
    (lexer.depth() == 0
        && !lexer.in_parameter()
        && lexer.quote().is_none()
        && !lexer.dangling_escape()
        && !redirect_target
        && !(skip_prefix && shell_assignment_value(word, syntax).is_some()))
    .then_some(word)
}

#[derive(Default)]
pub(crate) struct ShellSegment {
    pub(crate) words: Vec<String>,
    pub(crate) redirect_target: bool,
}

pub(crate) fn shell_segment_words_before(
    buffer: &str,
    word_start: usize,
    syntax: ShellSyntax,
) -> ShellSegment {
    let Some(prefix) = buffer.get(..word_start) else {
        return ShellSegment::default();
    };
    // Only the innermost open substitution determines which command gets
    // completed. Closed substitutions belong to their surrounding words.
    let mut lexer = ShellLexer::new(prefix, syntax);
    if syntax.is_posix()
        && ["$(", "<(", ">("]
            .iter()
            .any(|start| prefix.contains(start))
    {
        for _ in lexer.by_ref() {}
    }
    let prefix = &prefix[lexer.scope_start()..];
    let mut lexer = ShellLexer::new(prefix, syntax);
    let mut segment = ShellSegment::default();
    let mut word = String::new();
    while let Some(span) = lexer.next() {
        let text = &prefix[span.range.clone()];
        let raw_word = span
            .word_start
            .map_or("", |start| &prefix[start..span.range.start]);
        match span.kind {
            SpanKind::Whitespace if text.contains('\n') => {
                word.clear();
                segment.words.clear();
                segment.redirect_target = false;
            }
            SpanKind::Whitespace => push_shell_word(&mut segment, &mut word, raw_word, syntax),
            SpanKind::Operator {
                is_redirection: true,
            } => {
                if is_redirect_fd(text, raw_word) {
                    word.clear();
                } else {
                    push_shell_word(&mut segment, &mut word, raw_word, syntax);
                }
                segment.redirect_target = true;
            }
            SpanKind::Operator {
                is_redirection: false,
            } => {
                if text.starts_with(is_command_separator_char) {
                    word.clear();
                    segment.words.clear();
                    segment.redirect_target = false;
                } else {
                    push_shell_word(&mut segment, &mut word, raw_word, syntax);
                    segment.words.push(text.to_owned());
                }
            }
            SpanKind::Quoted {
                quote,
                open_bytes,
                close_bytes,
            } => {
                append_word_piece(
                    &mut word,
                    &text[open_bytes..text.len() - close_bytes],
                    Some(quote),
                    syntax,
                );
            }
            SpanKind::UnquotedWord => append_word_piece(&mut word, text, None, syntax),
            SpanKind::Variable => word.push_str(text),
            SpanKind::SubstStart => {
                let mut end = prefix.len();
                while let Some(nested) = lexer.next() {
                    if lexer.depth() == 0 {
                        end = nested.range.end;
                        break;
                    }
                }
                word.push_str(&prefix[span.range.start..end]);
            }
            SpanKind::Comment | SpanKind::Continuation | SpanKind::SubstEnd => {}
        }
    }
    let raw_word = lexer.word_start().map_or("", |start| &prefix[start..]);
    push_shell_word(&mut segment, &mut word, raw_word, syntax);
    segment
}

fn append_word_piece(
    word: &mut String,
    mut text: &str,
    quote: Option<char>,
    syntax: ShellSyntax,
) {
    while let Some(ch) = text.chars().next() {
        let rest = &text[ch.len_utf8()..];
        let escaped = match quote {
            Some(quote) => quoted_escape(ch, text, quote, syntax),
            None if Some(ch) == syntax.unquoted_escape() => rest
                .chars()
                .next()
                .map(|next| (next, ch.len_utf8() + next.len_utf8())),
            None => None,
        };
        if let Some((literal, bytes)) = escaped {
            if literal != '\n' {
                word.push(literal);
            }
            text = &text[bytes..];
        } else {
            word.push(ch);
            text = rest;
        }
    }
}

pub(crate) fn is_redirect_fd(
    operator: &str,
    word: &str,
) -> bool {
    operator.starts_with(['<', '>']) && word.bytes().all(|byte| byte.is_ascii_digit())
}

fn push_shell_word(
    segment: &mut ShellSegment,
    word: &mut String,
    raw_word: &str,
    syntax: ShellSyntax,
) {
    if word.is_empty() && !raw_word.starts_with(['\'', '"']) {
        return;
    }
    let assignment = segment.words.is_empty() && shell_assignment_value(raw_word, syntax).is_some();
    if segment.redirect_target || assignment {
        segment.redirect_target = false;
        word.clear();
    } else {
        segment.words.push(std::mem::take(word));
    }
}

pub(crate) fn is_path_separator(ch: char) -> bool {
    ch == '/' || cfg!(windows) && ch == '\\'
}

#[cfg(test)]
mod tests {
    use super::ShellSyntax;
    use super::current_completion_word;
    use super::first_command_word;
    use super::shell_segment_words_before;

    #[test]
    fn nushell_bare_backslash_does_not_escape_the_word_boundary() {
        let path = "C:\\tools\\";
        let command = format!("{path} argument");
        assert_eq!(
            first_command_word(&command, ShellSyntax::Nushell),
            Some(path),
        );
        let word = current_completion_word(&command, path.len(), ShellSyntax::Nushell).unwrap();
        assert_eq!(word.prefix, path);
    }

    #[test]
    fn fish_completion_does_not_treat_an_escaped_apostrophe_as_the_closing_quote() {
        let command = r"cat 'foo\' bar'";
        let cursor = r"cat 'foo\".len();
        assert!(current_completion_word(command, cursor, ShellSyntax::Fish).is_none());
    }

    #[test]
    fn history_command_words_skip_substitutions_in_leading_assignments_and_redirects() {
        for command in [
            "ROOT=$(pwd) git status",
            r#"ROOT="$(echo "$(pwd)")" git status"#,
            ">$(pwd)/log git status",
        ] {
            assert_eq!(
                first_command_word(command, ShellSyntax::Posix),
                Some("git"),
                "{command}"
            );
        }
    }

    #[test]
    fn only_a_bare_newline_starts_another_command() {
        for (prefix, expected) in [
            ("echo first\n", true),
            ("echo 'first\n' ", false),
            ("echo first \\\n", false),
        ] {
            assert_eq!(
                shell_segment_words_before(prefix, prefix.len(), ShellSyntax::Posix,)
                    .words
                    .is_empty(),
                expected
            );
        }
    }
}

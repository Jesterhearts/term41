use crate::PathCompletionSyntax;
use crate::shell_words::CommandSubstitutions;
use crate::shell_words::fish_single_quoted_escape;
use crate::shell_words::is_posix_shell;
use crate::shell_words::shell_assignment_value;
use crate::shell_words::starts_command_substitution;
use crate::shell_words::starts_pid_expansion;
use crate::shell_words::supports_shell_assignments;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightKind {
    Plain,
    Command,
    Keyword,
    Builtin,
    String,
    Variable,
    Operator,
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub kind: HighlightKind,
}

pub fn highlight_shell(text: &str) -> Vec<HighlightSpan> {
    highlight_shell_with_escape(text, '\\', PathCompletionSyntax::ShellEscapes)
}

#[derive(Clone, Copy)]
struct HighlightContext {
    command_position: bool,
    redirect_target: bool,
    assignment_word: bool,
    word_boundary: bool,
    in_double_quote: bool,
}

impl Default for HighlightContext {
    fn default() -> Self {
        Self {
            command_position: true,
            redirect_target: false,
            assignment_word: false,
            word_boundary: true,
            in_double_quote: false,
        }
    }
}

pub(crate) fn highlight_shell_with_escape(
    text: &str,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let mut context = HighlightContext::default();
    let mut substitutions = CommandSubstitutions::default();
    let posix = is_posix_shell(escape_character, syntax);
    let skip_assignments = supports_shell_assignments(escape_character, syntax);
    let mut i = 0;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("valid char boundary");
        let quote = context.in_double_quote.then_some('"');
        if posix && starts_command_substitution(&text[i..], quote) {
            context.word_boundary = false;
            context.command_position &= context.redirect_target || context.assignment_word;
            substitutions.enter(std::mem::take(&mut context));
            spans.push(span(i, i + 2, HighlightKind::Operator));
            i += 2;
            continue;
        }
        if context.in_double_quote {
            let (end, interrupted) = quoted_span_end(text, i, '"', escape_character, syntax);
            spans.push(span(i, end, HighlightKind::String));
            context.in_double_quote = interrupted;
            i = end;
            continue;
        }
        if let Some(outer) = substitutions.parenthesis(ch) {
            context = outer;
            spans.push(span(i, i + 1, HighlightKind::Operator));
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            let end = text.len() - text[i..].trim_start_matches(char::is_whitespace).len();
            if text[i..end].contains('\n') {
                context.command_position = true;
                context.redirect_target = false;
            } else if !context.word_boundary {
                context.redirect_target = false;
            }
            context.assignment_word = false;
            context.word_boundary = true;
            spans.push(span(i, end, HighlightKind::Plain));
            i = end;
            continue;
        }

        if ch == '#' && context.word_boundary {
            let end = text[i..].find('\n').map_or(text.len(), |offset| i + offset);
            spans.push(span(i, end, HighlightKind::Comment));
            i = end;
            continue;
        }

        if ch == escape_character
            && context.word_boundary
            && text[i + ch.len_utf8()..].starts_with('\n')
        {
            // A line continuation between words neither starts a word nor ends
            // the command.
            let end = i + ch.len_utf8() + 1;
            spans.push(span(i, end, HighlightKind::Plain));
            i = end;
            continue;
        }

        if is_operator_char(ch) {
            let (operator, is_redirection) = shell_operator(&text[i..]);
            let end = i + operator.len();
            spans.push(span(i, end, HighlightKind::Operator));
            i = end;
            context.redirect_target = is_redirection;
            context.assignment_word = false;
            if !is_redirection {
                context.command_position = true;
            }
            context.word_boundary = true;
            continue;
        }

        // Redirect targets and assignments can span both quoted and unquoted
        // text. Neither consumes the command position.
        let at_word_start = context.word_boundary;
        context.word_boundary = false;
        if ch == '\'' || ch == '"' {
            let (end, interrupted) = quoted_span_end(text, i + 1, ch, escape_character, syntax);
            spans.push(span(i, end, HighlightKind::String));
            context.in_double_quote = interrupted;
            i = end;
            context.command_position &= context.redirect_target || context.assignment_word;
            continue;
        }

        if ch == '$' {
            let end = if posix && starts_pid_expansion(&text[i..], None) {
                i + 2
            } else {
                variable_span_end(text, i)
            };
            spans.push(span(i, end, HighlightKind::Variable));
            i = end;
            context.command_position &= context.redirect_target || context.assignment_word;
            continue;
        }

        let end = unquoted_word_end(text, i, escape_character);
        let word = &text[i..end];
        if at_word_start && context.command_position && !context.redirect_target && skip_assignments
        {
            context.assignment_word = shell_assignment_value(word, syntax).is_some();
        }
        let redirect_fd = at_word_start
            && word.bytes().all(|byte| byte.is_ascii_digit())
            && text[end..].starts_with(['<', '>']);
        let preserves_command_position =
            context.redirect_target || redirect_fd || context.assignment_word;
        let kind = if preserves_command_position {
            HighlightKind::Plain
        } else if is_shell_keyword(word) {
            HighlightKind::Keyword
        } else if is_shell_builtin(word) {
            HighlightKind::Builtin
        } else if context.command_position {
            HighlightKind::Command
        } else {
            HighlightKind::Plain
        };
        spans.push(span(i, end, kind));
        i = end;
        context.command_position &= preserves_command_position;
    }
    spans
}

pub(crate) fn shell_operator(text: &str) -> (&str, bool) {
    for operator in [
        "<<<", "<<-", "&>>", "<<", ">>", "<>", "<&", ">&", ">|", "&>", "<", ">",
    ] {
        if text.starts_with(operator) {
            return (operator, true);
        }
    }
    for operator in ["&&", "||", "|&", ";;", ";&"] {
        if text.starts_with(operator) {
            return (operator, false);
        }
    }
    (&text[..1], false)
}

pub(crate) fn is_operator_char(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '<' | '>' | '(' | ')')
}

pub(crate) fn is_command_separator_char(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '(')
}

fn span(
    start: usize,
    end: usize,
    kind: HighlightKind,
) -> HighlightSpan {
    HighlightSpan { start, end, kind }
}

fn unquoted_word_end(
    text: &str,
    start: usize,
    escape_character: char,
) -> usize {
    let mut chars = text[start..].char_indices();
    while let Some((offset, ch)) = chars.next() {
        if ch == escape_character {
            chars.next();
        } else if ch.is_whitespace() || is_operator_char(ch) || matches!(ch, '\'' | '"' | '$') {
            return start + offset;
        }
    }
    text.len()
}

fn quoted_span_end(
    text: &str,
    mut i: usize,
    quote: char,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> (usize, bool) {
    let mut escaped = false;
    let allows_substitution = quote == '"' && is_posix_shell(escape_character, syntax);
    while i < text.len() {
        if quote == '\''
            && syntax == PathCompletionSyntax::Fish
            && fish_single_quoted_escape(&text[i..]).is_some()
        {
            i += 2;
            continue;
        }
        if allows_substitution && !escaped {
            if starts_command_substitution(&text[i..], Some(quote)) {
                return (i, true);
            }
            if starts_pid_expansion(&text[i..], Some(quote)) {
                i += 2;
                continue;
            }
        }
        let ch = text[i..].chars().next().expect("valid char boundary");
        i += ch.len_utf8();
        if quote == '"' && ch == escape_character && !escaped {
            escaped = true;
            continue;
        }
        if ch == quote && !escaped {
            break;
        }
        escaped = false;
    }
    (i, false)
}

fn variable_span_end(
    text: &str,
    start: usize,
) -> usize {
    let mut i = start + 1;
    if text[i..].starts_with('{') {
        i += 1;
        while i < text.len() {
            let ch = text[i..].chars().next().expect("valid char boundary");
            i += ch.len_utf8();
            if ch == '}' {
                break;
            }
        }
        return i;
    }
    while i < text.len() {
        let ch = text[i..].chars().next().expect("valid char boundary");
        if !(ch == '_' || ch.is_ascii_alphanumeric()) {
            break;
        }
        i += ch.len_utf8();
    }
    i.max(start + 1)
}

fn is_shell_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "in"
            | "function"
            | "time"
    )
}

fn is_shell_builtin(word: &str) -> bool {
    matches!(
        word,
        "alias"
            | "bg"
            | "cd"
            | "command"
            | "dirs"
            | "echo"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "fg"
            | "jobs"
            | "popd"
            | "pushd"
            | "pwd"
            | "read"
            | "set"
            | "shift"
            | "source"
            | "test"
            | "trap"
            | "type"
            | "ulimit"
            | "umask"
            | "unalias"
            | "unset"
    )
}

#[cfg(test)]
mod tests {
    use super::HighlightKind::*;
    use super::PathCompletionSyntax;
    use super::highlight_shell;
    use super::highlight_shell_with_escape;
    use super::span;

    #[test]
    fn highlights_shell_constructs() {
        assert_eq!(
            highlight_shell("if echo \"$HOME\" # comment"),
            [
                span(0, 2, Keyword),
                span(2, 3, Plain),
                span(3, 7, Builtin),
                span(7, 8, Plain),
                span(8, 15, String),
                span(15, 16, Plain),
                span(16, 25, Comment),
            ]
        );
    }

    #[test]
    fn bare_newline_starts_a_command_after_indentation() {
        assert_eq!(
            highlight_shell("printf x\n\tcargo y"),
            [
                span(0, 6, Command),
                span(6, 7, Plain),
                span(7, 8, Plain),
                span(8, 10, Plain),
                span(10, 15, Command),
                span(15, 16, Plain),
                span(16, 17, Plain),
            ]
        );
    }

    #[test]
    fn redirection_targets_do_not_consume_command_position() {
        for (text, expected) in [
            (
                "echo hello > output.txt",
                vec![
                    ("echo", Builtin),
                    ("hello", Plain),
                    (">", Operator),
                    ("output.txt", Plain),
                ],
            ),
            (
                "2>>\"$dir\"echo cargo | grep x &> test",
                vec![
                    ("2", Plain),
                    (">>", Operator),
                    ("\"$dir\"", String),
                    ("echo", Plain),
                    ("cargo", Command),
                    ("|", Operator),
                    ("grep", Command),
                    ("x", Plain),
                    ("&>", Operator),
                    ("test", Plain),
                ],
            ),
        ] {
            let tokens: Vec<_> = highlight_shell(text)
                .into_iter()
                .map(|span| (&text[span.start..span.end], span.kind))
                .filter(|(word, _)| *word != " ")
                .collect();
            assert_eq!(tokens, expected);
        }
    }

    #[test]
    fn leading_assignments_do_not_consume_command_position() {
        for text in [
            "FOO=bar cargo build",
            "FOO+=bar cargo build",
            "FOO=\"$HOME\"/bin BAR=$PATH:baz cargo build",
            "echo x; FOO=bar cargo build",
        ] {
            let commands: Vec<_> = highlight_shell(text)
                .into_iter()
                .filter(|span| span.kind == Command)
                .map(|span| &text[span.start..span.end])
                .collect();
            assert_eq!(commands, ["cargo"], "{text}");
        }
    }

    #[test]
    fn nested_substitutions_restore_the_outer_highlight_context() {
        let text = r#"ROOT="$(outer "$(inner x)")" git checkout $(path) --detach"#;
        let commands: Vec<_> = highlight_shell(text)
            .into_iter()
            .filter(|span| span.kind == Command)
            .map(|span| &text[span.start..span.end])
            .collect();
        assert_eq!(commands, ["outer", "inner", "git", "path"]);
    }

    #[test]
    fn quoted_newlines_stay_in_string_spans() {
        assert_eq!(
            highlight_shell("printf 'a\n#b' \"c\\\nd\" cargo"),
            [
                span(0, 6, Command),
                span(6, 7, Plain),
                span(7, 13, String),
                span(13, 14, Plain),
                span(14, 20, String),
                span(20, 21, Plain),
                span(21, 26, Plain),
            ]
        );
    }

    #[test]
    fn fish_single_quoted_escapes_do_not_hide_the_pipeline() {
        for quoted in [r"'it\'s fine'", r"'path\\'", r"'path\name'"] {
            let text = format!("echo {quoted} | grep fine");
            let tokens: Vec<_> =
                highlight_shell_with_escape(&text, '\\', PathCompletionSyntax::Fish)
                    .into_iter()
                    .map(|span| (&text[span.start..span.end], span.kind))
                    .filter(|(word, _)| *word != " ")
                    .collect();
            assert_eq!(
                tokens,
                [
                    ("echo", Builtin),
                    (quoted, String),
                    ("|", Operator),
                    ("grep", Command),
                    ("fine", Plain),
                ],
            );
        }
    }

    #[test]
    fn escaped_newlines_preserve_command_and_word_boundaries() {
        let expected = [
            span(0, 6, Command),
            span(6, 7, Plain),
            span(7, 9, Plain),
            span(9, 10, Plain),
            span(10, 15, Plain),
            span(15, 16, Plain),
            span(16, 22, Plain),
            span(22, 23, Plain),
            span(23, 27, Command),
        ];
        assert_eq!(highlight_shell("printf \\\n cargo a\\\n#é\nnext"), expected);
        assert_eq!(
            highlight_shell_with_escape(
                "printf `\n cargo a`\n#é\nnext",
                '`',
                PathCompletionSyntax::ShellEscapes,
            ),
            expected
        );
    }

    #[test]
    fn comments_start_at_word_boundaries_and_end_before_newline() {
        assert_eq!(
            highlight_shell("git#tag # a\\\n\tcargo # end"),
            [
                span(0, 7, Command),
                span(7, 8, Plain),
                span(8, 12, Comment),
                span(12, 14, Plain),
                span(14, 19, Command),
                span(19, 20, Plain),
                span(20, 25, Comment),
            ]
        );
    }
}

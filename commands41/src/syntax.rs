use crate::ShellSyntax;
use crate::shell_lexer::MAX_SUBSTITUTION_DEPTH;
use crate::shell_lexer::ShellLexer;
use crate::shell_lexer::SpanKind;
use crate::shell_lexer::shell_assignment_value;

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
    highlight_shell_with_syntax(text, ShellSyntax::Posix)
}

#[derive(Clone, Copy)]
struct HighlightContext {
    command_position: bool,
    redirect_target: bool,
    assignment_word: bool,
}

impl Default for HighlightContext {
    fn default() -> Self {
        Self {
            command_position: true,
            redirect_target: false,
            assignment_word: false,
        }
    }
}

pub fn highlight_shell_with_syntax(
    text: &str,
    syntax: ShellSyntax,
) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let mut context = HighlightContext::default();
    let mut outer = [context; MAX_SUBSTITUTION_DEPTH];
    let mut lexer = ShellLexer::new(text, syntax);
    while let Some(token) = lexer.next() {
        let raw = &text[token.range.clone()];
        let preserves_command = context.redirect_target || context.assignment_word;
        let kind = match token.kind {
            SpanKind::SubstStart => {
                context.command_position &= preserves_command;
                outer[lexer.depth() - 1] = std::mem::take(&mut context);
                HighlightKind::Operator
            }
            SpanKind::SubstEnd => {
                context = outer[lexer.depth()];
                HighlightKind::Operator
            }
            SpanKind::Whitespace => {
                if raw.contains('\n') {
                    context.command_position = true;
                    context.redirect_target = false;
                } else if token.word_start.is_some() {
                    context.redirect_target = false;
                }
                context.assignment_word = false;
                HighlightKind::Plain
            }
            SpanKind::Continuation => HighlightKind::Plain,
            SpanKind::Comment => HighlightKind::Comment,
            SpanKind::Operator { is_redirection } => {
                context.redirect_target = is_redirection;
                context.assignment_word = false;
                if !is_redirection {
                    context.command_position = true;
                }
                HighlightKind::Operator
            }
            SpanKind::Quoted { .. } => {
                context.command_position &= preserves_command;
                HighlightKind::String
            }
            SpanKind::Variable => {
                context.command_position &= preserves_command;
                HighlightKind::Variable
            }
            SpanKind::UnquotedWord => {
                if token.word_start.is_none()
                    && context.command_position
                    && !context.redirect_target
                {
                    context.assignment_word = shell_assignment_value(raw, syntax).is_some();
                }
                let redirect_fd = token.word_start.is_none()
                    && raw.bytes().all(|byte| byte.is_ascii_digit())
                    && text[token.range.end..].starts_with(['<', '>']);
                let preserves_command =
                    context.redirect_target || context.assignment_word || redirect_fd;
                let kind = if preserves_command {
                    HighlightKind::Plain
                } else if is_shell_keyword(raw) {
                    HighlightKind::Keyword
                } else if is_shell_builtin(raw) {
                    HighlightKind::Builtin
                } else if context.command_position {
                    HighlightKind::Command
                } else {
                    HighlightKind::Plain
                };
                context.command_position &= preserves_command;
                kind
            }
        };
        spans.push(span(token.range.start, token.range.end, kind));
    }
    spans
}

fn span(
    start: usize,
    end: usize,
    kind: HighlightKind,
) -> HighlightSpan {
    HighlightSpan { start, end, kind }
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
    use super::ShellSyntax;
    use super::highlight_shell;
    use super::highlight_shell_with_syntax;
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
    fn substitutions_in_parameter_expansions_highlight_the_inner_command() {
        for text in ["echo ${root:-$(git ch", "echo ${root:-$(git checkout)}"] {
            let commands: Vec<_> = highlight_shell(text)
                .into_iter()
                .filter(|span| span.kind == Command)
                .map(|span| &text[span.start..span.end])
                .collect();
            assert_eq!(commands, ["git"]);
        }
    }

    #[test]
    fn powershell_braced_variable_names_can_contain_quotes() {
        let text = "${env:O'Brien}; git ch";
        let spans = highlight_shell_with_syntax(text, ShellSyntax::PowerShell);
        let tokens: Vec<_> = spans
            .into_iter()
            .map(|span| (&text[span.start..span.end], span.kind))
            .collect();
        assert_eq!(
            tokens,
            [
                ("${env:O'Brien}", Variable),
                (";", Operator),
                (" ", Plain),
                ("git", Command),
                (" ", Plain),
                ("ch", Plain),
            ]
        );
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
            let tokens: Vec<_> = highlight_shell_with_syntax(&text, ShellSyntax::Fish)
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
            highlight_shell_with_syntax("printf `\n cargo a`\n#é\nnext", ShellSyntax::PowerShell,),
            expected
        );
    }

    #[test]
    fn nushell_bare_backslash_does_not_escape_whitespace() {
        let text = "run path\\ next \\\nother";
        let spans = highlight_shell_with_syntax(text, ShellSyntax::Nushell);
        let tokens: Vec<_> = spans
            .into_iter()
            .map(|span| (&text[span.start..span.end], span.kind))
            .collect();
        assert_eq!(
            tokens,
            [
                ("run", Command),
                (" ", Plain),
                ("path\\", Plain),
                (" ", Plain),
                ("next", Plain),
                (" ", Plain),
                ("\\", Plain),
                ("\n", Plain),
                ("other", Command)
            ]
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

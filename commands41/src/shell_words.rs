use std::ops::Range;

use crate::PathCompletionSyntax;
use crate::syntax::is_command_separator_char;
use crate::syntax::is_operator_char;
use crate::syntax::shell_operator;

pub(crate) fn powershell_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}'..='\u{201b}')
}

pub(crate) fn unquoted_escape_character(
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Option<char> {
    (syntax != PathCompletionSyntax::Nushell).then_some(escape_character)
}

pub(crate) fn double_quoted_char_needs_escape(
    ch: char,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    ch == '"'
        || ch == '$'
        || ch == escape_character
        || (escape_character == '`' && matches!(ch, '\u{201c}'..='\u{201f}'))
        || (syntax == PathCompletionSyntax::ShellEscapes && escape_character == '\\' && ch == '`')
}

pub(crate) fn double_quoted_escape_consumes(
    next: char,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    match (syntax, escape_character) {
        (PathCompletionSyntax::Nushell, _) => matches!(next, '\\' | '"'),
        (_, '\\') => {
            next == '\n' || double_quoted_char_needs_escape(next, escape_character, syntax)
        }
        _ => true,
    }
}

pub(crate) fn fish_single_quoted_escape(text: &str) -> Option<char> {
    text.strip_prefix('\\')?
        .chars()
        .next()
        .filter(|ch| matches!(ch, '\\' | '\''))
}

pub(crate) struct CompletionWord<'a> {
    pub(crate) start: usize,
    pub(crate) prefix: &'a str,
    pub(crate) closing_quote: Option<char>,
}

pub(crate) fn current_completion_word(
    buffer: &str,
    cursor: usize,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Option<CompletionWord<'_>> {
    if cursor > buffer.len() || !buffer.is_char_boundary(cursor) {
        return None;
    }
    let (scan, _) = scan_shell_words(&buffer[..cursor], escape_character, syntax, false, None);
    if !cursor_at_completion_word_end(buffer, cursor, scan, escape_character) {
        return None;
    }
    let start = scan.start;
    Some(CompletionWord {
        start,
        prefix: &buffer[start..cursor],
        closing_quote: scan
            .quote
            .filter(|&quote| buffer[cursor..].starts_with(quote)),
    })
}

#[derive(Debug, Default, Clone, Copy)]
struct CompletionWordScan {
    start: usize,
    quote: Option<char>,
    escaping_next: bool,
    in_comment: bool,
}

impl CompletionWordScan {
    fn consume(
        &mut self,
        ch: char,
        escape_character: char,
        syntax: PathCompletionSyntax,
    ) -> bool {
        if self.escaping_next {
            self.escaping_next = false;
            return false;
        }
        match self.quote {
            Some('\'') if syntax == PathCompletionSyntax::Fish && ch == '\\' => {
                self.escaping_next = true;
            }
            Some('"') if ch == escape_character => self.escaping_next = true,
            Some(quote) if ch == quote => self.quote = None,
            Some(_) => {}
            None if Some(ch) == unquoted_escape_character(escape_character, syntax) => {
                self.escaping_next = true;
            }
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
    syntax: PathCompletionSyntax,
) -> Option<&str> {
    let command = command.trim_start_matches(|ch| shell_whitespace(ch, escape_character));
    if supports_word_comments(escape_character, syntax) && command.starts_with('#') {
        return None;
    }
    let (scan, end) = scan_shell_words(command, escape_character, syntax, true, None);
    (end > 0 && scan.start == 0 && scan.quote.is_none() && !scan.escaping_next)
        .then(|| &command[..end])
}

/// Find the command in the first shell segment, keeping its original spelling.
pub(crate) fn first_command_word(
    command: &str,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Option<&str> {
    if !supports_shell_assignments(escape_character, syntax) {
        return first_shell_word(command, escape_character, syntax);
    }

    let mut remaining = command.trim_start_matches([' ', '\t', '\n']);
    loop {
        remaining = trim_shell_prefix_gap(remaining);
        if remaining.starts_with('\n') {
            return None;
        }
        if is_posix_shell(escape_character, syntax)
            && let Some(target) = leading_redirection_target(remaining)
        {
            let target = trim_shell_prefix_gap(target);
            if target.starts_with('\n') {
                return None;
            }
            let word = first_shell_word(target, escape_character, syntax)?;
            remaining = &target[word.len()..];
        } else {
            let word = first_shell_word(remaining, escape_character, syntax)?;
            if shell_assignment_value(word, syntax).is_none() {
                return Some(word);
            }
            remaining = &remaining[word.len()..];
        }
    }
}

fn leading_redirection_target(command: &str) -> Option<&str> {
    let after_fd = command.trim_start_matches(|ch: char| ch.is_ascii_digit());
    if after_fd.starts_with(['<', '>']) || (after_fd == command && after_fd.starts_with("&>")) {
        let (operator, _) = shell_operator(after_fd);
        Some(&after_fd[operator.len()..])
    } else {
        None
    }
}

fn trim_shell_prefix_gap(mut text: &str) -> &str {
    loop {
        text = text.trim_start_matches([' ', '\t']);
        let Some(rest) = text.strip_prefix("\\\n") else {
            return text;
        };
        text = rest;
    }
}

fn scan_shell_words(
    text: &str,
    escape_character: char,
    syntax: PathCompletionSyntax,
    first_only: bool,
    mut ranges: Option<&mut Vec<Range<usize>>>,
) -> (CompletionWordScan, usize) {
    let mut scan = CompletionWordScan::default();
    let supports_comments = supports_word_comments(escape_character, syntax);
    let posix = is_posix_shell(escape_character, syntax);
    let mut substitutions = CommandSubstitutions::default();
    let mut chars = text.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if scan.in_comment {
            if ch == '\n' {
                scan.in_comment = false;
                scan.start = idx + 1;
            }
            continue;
        }
        if supports_comments && idx == scan.start && ch == '#' {
            scan.in_comment = true;
            continue;
        }
        if supports_comments && ch == '\n' && scan.escaping_next && idx == scan.start + 1 {
            // A line continuation at a word boundary does not start a word.
            if !first_only || !substitutions.is_empty() {
                scan.start = idx + 1;
            }
        }
        if posix && !scan.escaping_next {
            if starts_pid_expansion(&text[idx..], scan.quote) {
                chars.next();
                continue;
            }
            if starts_command_substitution(&text[idx..], scan.quote) {
                let range = ranges.as_mut().map(|ranges| {
                    let range = ranges.len();
                    ranges.push(idx..usize::MAX);
                    range
                });
                substitutions.enter((scan, range));
                chars.next();
                scan = CompletionWordScan {
                    start: idx + 2,
                    ..Default::default()
                };
                continue;
            }
            if scan.quote.is_none()
                && let Some((outer, range)) = substitutions.parenthesis(ch)
            {
                if let (Some(ranges), Some(range)) = (ranges.as_mut(), range) {
                    ranges[range].end = idx + 1;
                }
                scan = outer;
                continue;
            }
        }
        if scan.consume(ch, escape_character, syntax) {
            if first_only && substitutions.is_empty() {
                return (scan, idx);
            }
            scan.start = idx + ch.len_utf8();
        }
    }
    (scan, text.len())
}

pub(crate) fn starts_command_substitution(
    text: &str,
    quote: Option<char>,
) -> bool {
    (quote != Some('\'') && text.starts_with("$("))
        || (quote.is_none() && (text.starts_with("<(") || text.starts_with(">(")))
}

pub(crate) fn starts_pid_expansion(
    text: &str,
    quote: Option<char>,
) -> bool {
    quote != Some('\'') && text.starts_with("$$")
}

pub(crate) struct CommandSubstitutions<T>(Vec<(T, usize)>);

impl<T> Default for CommandSubstitutions<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> CommandSubstitutions<T> {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn enter(
        &mut self,
        outer: T,
    ) {
        self.0.push((outer, 0));
    }

    pub(crate) fn parenthesis(
        &mut self,
        ch: char,
    ) -> Option<T> {
        let (_, group_depth) = self.0.last_mut()?;
        // A parenthesized group inside the substitution has its own closing
        // parenthesis. Only the next unmatched `)` restores the outer word.
        match ch {
            '(' => *group_depth += 1,
            ')' if *group_depth == 0 => return self.0.pop().map(|(outer, _)| outer),
            ')' => *group_depth -= 1,
            _ => {}
        }
        None
    }
}

fn cursor_at_completion_word_end(
    buffer: &str,
    cursor: usize,
    scan: CompletionWordScan,
    escape_character: char,
) -> bool {
    if scan.in_comment {
        return false;
    }
    let mut suffix = buffer[cursor..].chars();
    let Some(ch) = suffix.next() else {
        return true;
    };
    if scan.escaping_next {
        return false;
    }
    let is_boundary = |ch| shell_whitespace(ch, escape_character) || is_operator_char(ch);
    match scan.quote {
        Some(quote) => ch == quote && suffix.next().is_none_or(is_boundary),
        None => is_boundary(ch),
    }
}

#[derive(Default)]
pub(crate) struct ShellSegment {
    pub(crate) words: Vec<String>,
    pub(crate) redirect_target: bool,
}

pub(crate) fn shell_segment_words_before(
    buffer: &str,
    word_start: usize,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> ShellSegment {
    let Some(prefix) = buffer.get(..word_start) else {
        return ShellSegment::default();
    };
    let mut segment = ShellSegment::default();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;

    let posix = is_posix_shell(escape_character, syntax);
    let supports_comments = supports_word_comments(escape_character, syntax);
    let assignment_syntax = supports_shell_assignments(escape_character, syntax).then_some(syntax);
    let mut ranges = Vec::new();
    if posix
        && ["$(", "<(", ">("]
            .into_iter()
            .any(|start| prefix.contains(start))
    {
        scan_shell_words(prefix, escape_character, syntax, false, Some(&mut ranges));
    }
    // Only the innermost open scope determines which command gets completed.
    // Closed substitutions in that scope belong to their surrounding words.
    let scope_start = ranges
        .iter()
        .rfind(|range| range.end == usize::MAX)
        .map_or(0, |range| range.start + 2);
    let mut raw_start = scope_start;
    let mut closed = ranges
        .into_iter()
        .skip_while(|range| range.start < scope_start)
        .peekable();
    let mut chars = prefix[scope_start..]
        .char_indices()
        .map(|(offset, ch)| (offset + scope_start, ch))
        .peekable();
    while let Some((offset, ch)) = chars.next() {
        if escaped {
            if ch != '\n' {
                word.push(ch);
            } else if supports_comments && offset == raw_start + 1 {
                raw_start = offset + 1;
            }
            escaped = false;
            continue;
        }

        if supports_comments && quote.is_none() && ch == '#' && offset == raw_start {
            while chars.peek().is_some_and(|&(_, next)| next != '\n') {
                chars.next();
            }
            continue;
        }
        if closed.peek().is_some_and(|range| range.start == offset) {
            let range = closed.next().unwrap();
            while closed.peek().is_some_and(|nested| nested.start < range.end) {
                closed.next();
            }
            while chars.peek().is_some_and(|&(next, _)| next < range.end) {
                chars.next();
            }
            word.push_str(&prefix[range]);
            continue;
        }

        match quote {
            Some('\'') => {
                if syntax == PathCompletionSyntax::Fish
                    && let Some(literal) = fish_single_quoted_escape(&prefix[offset..])
                {
                    chars.next();
                    word.push(literal);
                } else if escape_character == '`'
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
                if Some(ch) == unquoted_escape_character(escape_character, syntax) {
                    escaped = true;
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if posix
                    && is_operator_char(ch)
                    && let (operator, true) = shell_operator(&prefix[offset..])
                {
                    let raw_word = &prefix[raw_start..offset];
                    let redirect_fd = operator.starts_with(['<', '>'])
                        && raw_word.bytes().all(|byte| byte.is_ascii_digit());
                    if redirect_fd {
                        word.clear();
                    } else {
                        push_shell_word(&mut segment, &mut word, raw_word, assignment_syntax);
                    }
                    segment.redirect_target = true;
                    raw_start = offset + operator.len();
                    while chars.peek().is_some_and(|&(next, _)| next < raw_start) {
                        chars.next();
                    }
                } else if ch == '\n' || is_command_separator_char(ch) {
                    word.clear();
                    segment = ShellSegment::default();
                    raw_start = offset + ch.len_utf8();
                } else if shell_whitespace(ch, escape_character) {
                    push_shell_word(
                        &mut segment,
                        &mut word,
                        &prefix[raw_start..offset],
                        assignment_syntax,
                    );
                    raw_start = offset + ch.len_utf8();
                } else if is_operator_char(ch) {
                    push_shell_word(
                        &mut segment,
                        &mut word,
                        &prefix[raw_start..offset],
                        assignment_syntax,
                    );
                    segment.words.push(ch.to_string());
                    raw_start = offset + ch.len_utf8();
                } else {
                    word.push(ch);
                }
            }
        }
    }
    push_shell_word(
        &mut segment,
        &mut word,
        &prefix[raw_start..],
        assignment_syntax,
    );
    segment
}

pub(crate) fn is_posix_shell(
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    escape_character == '\\' && syntax == PathCompletionSyntax::ShellEscapes
}

fn supports_word_comments(
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    escape_character == '\\'
        && matches!(
            syntax,
            PathCompletionSyntax::ShellEscapes | PathCompletionSyntax::Fish
        )
}

fn push_shell_word(
    segment: &mut ShellSegment,
    word: &mut String,
    raw_word: &str,
    assignment_syntax: Option<PathCompletionSyntax>,
) {
    if word.is_empty() && !raw_word.starts_with(['\'', '"']) {
        return;
    }
    let assignment = segment.words.is_empty()
        && assignment_syntax
            .is_some_and(|syntax| shell_assignment_value(raw_word, syntax).is_some());
    if segment.redirect_target || assignment {
        segment.redirect_target = false;
        word.clear();
    } else {
        segment.words.push(std::mem::take(word));
    }
}

pub(crate) fn supports_shell_assignments(
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    escape_character == '\\' && syntax != PathCompletionSyntax::Nushell
}

pub(crate) fn shell_assignment_value(
    raw_word: &str,
    syntax: PathCompletionSyntax,
) -> Option<&str> {
    let (name, value) = raw_word.split_once('=')?;
    let name = if syntax == PathCompletionSyntax::ShellEscapes {
        name.strip_suffix('+').unwrap_or(name)
    } else {
        name
    };
    is_shell_assignment_name(name).then_some(value)
}

fn is_shell_assignment_name(name: &str) -> bool {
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
    use super::current_completion_word;
    use super::first_command_word;
    use super::shell_segment_words_before;

    #[test]
    fn nushell_bare_backslash_does_not_escape_the_word_boundary() {
        let path = "C:\\tools\\";
        let command = format!("{path} argument");
        assert_eq!(
            first_command_word(&command, '\\', PathCompletionSyntax::Nushell),
            Some(path),
        );
        let word =
            current_completion_word(&command, path.len(), '\\', PathCompletionSyntax::Nushell)
                .unwrap();
        assert_eq!(word.prefix, path);
    }

    #[test]
    fn history_command_words_skip_substitutions_in_leading_assignments_and_redirects() {
        for command in [
            "ROOT=$(pwd) git status",
            r#"ROOT="$(echo "$(pwd)")" git status"#,
            ">$(pwd)/log git status",
        ] {
            assert_eq!(
                first_command_word(command, '\\', PathCompletionSyntax::ShellEscapes),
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
                shell_segment_words_before(
                    prefix,
                    prefix.len(),
                    '\\',
                    PathCompletionSyntax::ShellEscapes,
                )
                .words
                .is_empty(),
                expected
            );
        }
    }
}

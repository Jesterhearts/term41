use std::ops::Range;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShellSyntax {
    #[default]
    Posix,
    Fish,
    PowerShell,
    Nushell,
}

impl ShellSyntax {
    pub fn escape_character(self) -> char {
        if self == Self::PowerShell { '`' } else { '\\' }
    }

    pub fn unquoted_escape(self) -> Option<char> {
        (self != Self::Nushell).then_some(self.escape_character())
    }

    pub fn is_posix(self) -> bool {
        self == Self::Posix
    }

    pub fn supports_assignments(self) -> bool {
        matches!(self, Self::Posix | Self::Fish)
    }

    pub fn supports_word_comments(self) -> bool {
        // Each supported shell recognizes a bare # at a word boundary.
        true
    }

    pub fn is_whitespace(
        self,
        ch: char,
    ) -> bool {
        if self == Self::PowerShell {
            ch.is_whitespace()
        } else {
            matches!(ch, ' ' | '\t' | '\n')
        }
    }

    pub(crate) fn closes_quote(
        self,
        quote: char,
        ch: char,
    ) -> bool {
        ch == quote
            || (self == Self::PowerShell
                && if quote == '\'' {
                    powershell_single_quote(ch)
                } else {
                    matches!(ch, '\u{201c}'..='\u{201f}')
                })
    }

    pub(crate) fn opening_quote(
        self,
        ch: char,
    ) -> Option<char> {
        ['\'', '"']
            .into_iter()
            .find(|&quote| self.closes_quote(quote, ch))
    }
}

pub(crate) fn powershell_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}'..='\u{201b}')
}

pub(crate) fn double_quoted_char_needs_escape(
    ch: char,
    syntax: ShellSyntax,
) -> bool {
    ch == '"'
        || ch == '$'
        || ch == syntax.escape_character()
        || (syntax == ShellSyntax::PowerShell && matches!(ch, '\u{201c}'..='\u{201f}'))
        || (syntax.is_posix() && ch == '`')
}

pub(crate) fn double_quoted_escape_consumes(
    next: char,
    syntax: ShellSyntax,
) -> bool {
    match syntax {
        ShellSyntax::Nushell => matches!(next, '\\' | '"'),
        ShellSyntax::PowerShell => true,
        ShellSyntax::Posix | ShellSyntax::Fish => {
            next == '\n' || double_quoted_char_needs_escape(next, syntax)
        }
    }
}

pub(crate) fn is_operator_char(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '<' | '>' | '(' | ')')
}

pub(crate) fn is_command_separator_char(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '(')
}

pub(crate) fn shell_assignment_value(
    raw_word: &str,
    syntax: ShellSyntax,
) -> Option<&str> {
    let (name, value) = raw_word.split_once('=')?;
    let name = if syntax.is_posix() {
        name.strip_suffix('+').unwrap_or(name)
    } else {
        name
    };
    let mut bytes = name.bytes();
    (syntax.supports_assignments()
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanKind {
    Whitespace,
    Comment,
    Continuation,
    Operator {
        is_redirection: bool,
    },
    SubstStart,
    SubstEnd,
    Quoted {
        quote: char,
        open_bytes: usize,
        close_bytes: usize,
    },
    UnquotedWord,
    Variable,
}

pub(crate) struct Span {
    pub(crate) range: Range<usize>,
    pub(crate) kind: SpanKind,
    pub(crate) word_start: Option<usize>,
}

#[derive(Clone, Copy, Default)]
struct Scope {
    start: usize,
    group_depth: usize,
    parameter_depth: usize,
    quote: Option<char>,
    word_start: Option<usize>,
}

// Limit nested analysis in an unfinished draft while keeping the scanner
// allocation-free. Past this depth, parentheses are treated as groups.
pub(crate) const MAX_SUBSTITUTION_DEPTH: usize = 32;

pub(crate) struct ShellLexer<'a> {
    text: &'a str,
    syntax: ShellSyntax,
    position: usize,
    scope: Scope,
    outer: [Scope; MAX_SUBSTITUTION_DEPTH],
    depth: usize,
    dangling_escape: bool,
    in_comment: bool,
}

impl<'a> ShellLexer<'a> {
    pub(crate) fn new(
        text: &'a str,
        syntax: ShellSyntax,
    ) -> Self {
        Self {
            text,
            syntax,
            position: 0,
            scope: Scope::default(),
            outer: [Scope::default(); MAX_SUBSTITUTION_DEPTH],
            depth: 0,
            dangling_escape: false,
            in_comment: false,
        }
    }

    pub(crate) fn scope_start(&self) -> usize {
        self.scope.start
    }

    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    pub(crate) fn word_start(&self) -> Option<usize> {
        self.scope.word_start
    }

    pub(crate) fn quote(&self) -> Option<char> {
        self.scope.quote
    }

    pub(crate) fn dangling_escape(&self) -> bool {
        self.dangling_escape
    }

    pub(crate) fn in_comment(&self) -> bool {
        self.in_comment
    }

    pub(crate) fn in_parameter(&self) -> bool {
        self.scope.parameter_depth != 0
    }

    fn starts_substitution(
        &self,
        text: &str,
    ) -> bool {
        self.syntax.is_posix()
            && self.depth < MAX_SUBSTITUTION_DEPTH
            && match self.scope.quote {
                Some('\'') => false,
                Some(_) => text.starts_with("$("),
                None => text.starts_with("$(") || text.starts_with("<(") || text.starts_with(">("),
            }
    }

    fn quoted(
        &mut self,
        quote: char,
        open_bytes: usize,
    ) -> SpanKind {
        self.scope.quote = Some(quote);
        self.position += open_bytes;
        let mut close_bytes = 0;
        while let Some(ch) = self.text[self.position..].chars().next() {
            let remaining = &self.text[self.position..];
            if self.starts_substitution(remaining) {
                break;
            }
            if quote == '"' && self.syntax.is_posix() && remaining.starts_with("$$") {
                self.position += 2;
                continue;
            }
            if let Some((_, bytes)) = quoted_escape(ch, remaining, quote, self.syntax) {
                self.position += bytes;
            } else {
                self.position += ch.len_utf8();
                if self.syntax.closes_quote(quote, ch) {
                    self.scope.quote = None;
                    close_bytes = ch.len_utf8();
                    break;
                }
                self.dangling_escape = ((quote == '"' && ch == self.syntax.escape_character())
                    || (quote == '\'' && self.syntax == ShellSyntax::Fish && ch == '\\'))
                    && self.position == self.text.len();
            }
        }
        SpanKind::Quoted {
            quote,
            open_bytes,
            close_bytes,
        }
    }

    fn unquoted_word(&mut self) {
        let escape = self.syntax.unquoted_escape();
        while let Some(ch) = self.text[self.position..].chars().next() {
            if Some(ch) == escape {
                self.position += ch.len_utf8();
                if let Some(next) = self.text[self.position..].chars().next() {
                    self.position += next.len_utf8();
                } else {
                    self.dangling_escape = true;
                }
            } else if self.syntax.is_whitespace(ch)
                || is_operator_char(ch)
                || self.syntax.opening_quote(ch).is_some()
                || ch == '$'
            {
                break;
            } else {
                self.position += ch.len_utf8();
            }
        }
    }

    fn variable(&mut self) {
        let remaining = &self.text[self.position..];
        if !self.syntax.is_posix() && remaining.starts_with("${") {
            // PowerShell permits quotes as literal characters in a braced name.
            self.position += remaining.find('}').map_or(remaining.len(), |end| end + 1);
            return;
        }
        if !self.in_parameter() && !remaining.starts_with("${") {
            self.position += variable_len(remaining, self.syntax);
            return;
        }
        while let Some(ch) = self.text[self.position..].chars().next() {
            let remaining = &self.text[self.position..];
            if self.starts_substitution(remaining) || self.syntax.opening_quote(ch).is_some() {
                break;
            }
            self.position += ch.len_utf8();
            if Some(ch) == self.syntax.unquoted_escape() {
                if let Some(next) = self.text[self.position..].chars().next() {
                    self.position += next.len_utf8();
                } else {
                    self.dangling_escape = true;
                }
            } else if remaining.starts_with("${") {
                self.scope.parameter_depth += 1;
                self.position += 1;
            } else if remaining.starts_with("$$") {
                self.position += 1;
            } else if ch == '}' {
                self.scope.parameter_depth -= 1;
                if !self.in_parameter() {
                    break;
                }
            }
        }
    }

    fn next_kind(
        &mut self,
        start: usize,
        ch: char,
    ) -> SpanKind {
        let remaining = &self.text[start..];
        if self.starts_substitution(remaining) {
            self.scope.word_start.get_or_insert(start);
            self.outer[self.depth] = self.scope;
            self.depth += 1;
            self.position += 2;
            self.scope = Scope {
                start: self.position,
                ..Scope::default()
            };
            return SpanKind::SubstStart;
        }
        if let Some(quote) = self.scope.quote {
            return self.quoted(quote, 0);
        }
        if self.in_parameter() {
            if let Some(quote) = self.syntax.opening_quote(ch) {
                return self.quoted(quote, ch.len_utf8());
            }
            self.variable();
            return SpanKind::Variable;
        }
        if self.syntax.is_whitespace(ch) {
            self.position = self.text.len()
                - remaining
                    .trim_start_matches(|ch| self.syntax.is_whitespace(ch))
                    .len();
            self.scope.word_start = None;
            return SpanKind::Whitespace;
        }
        if self.scope.word_start.is_none() {
            if ch == '#' && self.syntax.supports_word_comments() {
                self.position = remaining
                    .find('\n')
                    .map_or(self.text.len(), |offset| start + offset);
                self.in_comment = true;
                return SpanKind::Comment;
            }
            if Some(ch) == self.syntax.unquoted_escape()
                && remaining[ch.len_utf8()..].starts_with('\n')
            {
                self.position += ch.len_utf8() + 1;
                return SpanKind::Continuation;
            }
        }
        if is_operator_char(ch) {
            if self.depth != 0 {
                match ch {
                    '(' => self.scope.group_depth += 1,
                    ')' if self.scope.group_depth == 0 => {
                        self.depth -= 1;
                        self.scope = self.outer[self.depth];
                        self.position += 1;
                        return SpanKind::SubstEnd;
                    }
                    ')' => self.scope.group_depth -= 1,
                    _ => {}
                }
            }
            let (bytes, is_redirection) = shell_operator(remaining, self.syntax);
            self.position += bytes;
            self.scope.word_start = None;
            return SpanKind::Operator { is_redirection };
        }
        self.scope.word_start.get_or_insert(start);
        if let Some(quote) = self.syntax.opening_quote(ch) {
            self.quoted(quote, ch.len_utf8())
        } else if ch == '$' {
            self.variable();
            SpanKind::Variable
        } else {
            self.unquoted_word();
            SpanKind::UnquotedWord
        }
    }
}

impl Iterator for ShellLexer<'_> {
    type Item = Span;

    fn next(&mut self) -> Option<Self::Item> {
        let start = self.position;
        let ch = self.text[start..].chars().next()?;
        let word_start = self.scope.word_start;
        self.in_comment = false;
        let kind = self.next_kind(start, ch);
        Some(Span {
            range: start..self.position,
            kind,
            word_start,
        })
    }
}

fn shell_operator(
    text: &str,
    syntax: ShellSyntax,
) -> (usize, bool) {
    let redirects: &[_] = match syntax {
        ShellSyntax::Posix => &[
            "<<<", "<<-", "&>>", "<<", ">>", "<>", "<&", ">&", ">|", "&>", "<", ">",
        ],
        ShellSyntax::Fish => &["&>>", "&>", ">>", ">&", "<", ">"],
        ShellSyntax::PowerShell | ShellSyntax::Nushell => &[">>", ">&", ">"],
    };
    if let Some(op) = redirects.iter().find(|&&op| text.starts_with(op)) {
        // `>&` can include a following descriptor, which is still an operand.
        return (op.len(), true);
    }
    let bytes = ["&&", "||", "|&", ";;", ";&"]
        .into_iter()
        .find(|op| text.starts_with(op))
        .map_or(1, str::len);
    (bytes, false)
}

fn variable_len(
    text: &str,
    syntax: ShellSyntax,
) -> usize {
    if syntax.is_posix() && text.starts_with("$$") {
        2
    } else {
        1 + text[1..]
            .bytes()
            .take_while(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
            .count()
    }
}

/// Decode an escape at the start of quoted content, if it consumes a literal.
pub(crate) fn quoted_escape(
    ch: char,
    text: &str,
    quote: char,
    syntax: ShellSyntax,
) -> Option<(char, usize)> {
    // Only an escape prefix needs a lookahead. Callers already decoded ch.
    let (escaped, next) = match (quote, syntax) {
        ('\'', ShellSyntax::Fish) if ch == '\\' => {
            let next = text[1..]
                .chars()
                .next()
                .filter(|next| matches!(next, '\\' | '\''))?;
            (next, next)
        }
        (_, ShellSyntax::PowerShell) if syntax.closes_quote(quote, ch) => {
            let next = text[ch.len_utf8()..]
                .chars()
                .next()
                .filter(|&next| syntax.closes_quote(quote, next))?;
            (ch, next)
        }
        ('"', _) if ch == syntax.escape_character() => {
            let next = text[1..]
                .chars()
                .next()
                .filter(|&next| double_quoted_escape_consumes(next, syntax))?;
            (next, next)
        }
        _ => return None,
    };
    Some((escaped, ch.len_utf8() + next.len_utf8()))
}

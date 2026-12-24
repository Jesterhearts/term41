use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;

use super::BashHistoryFormat;
use super::MAX_HISTORY_BYTES;
use super::file_records::is_bash_timestamp;
use super::file_records::strip_line_ending;

// Bash's parser has 16 pending heredoc slots per command.
const MAX_PENDING_HEREDOCS: usize = 16;
// Keep lexical state bounded even when a damaged file never closes a
// substitution or arithmetic command.
const MAX_NESTED_SCOPES: usize = 1024;
const MAX_COMPOUND_DEPTH: usize = 1024;

#[derive(Default)]
pub(super) struct LineContext {
    seen_timestamp: bool,
    current: LexicalContext,
    outer_contexts: Vec<LexicalContext>,
    continued: bool,
    needs_command: bool,
    uncertain: bool,
}

#[derive(Default)]
struct LexicalContext {
    scope: Scope,
    quote: Option<Quote>,
    compounds: Vec<Compound>,
    command_words: CommandWords,
    redirect_operand_pending: bool,
    prefix: CommandPrefix,
    function_name_pending: bool,
    heredocs: VecDeque<Heredoc>,
    in_heredoc: bool,
    missing_heredoc_delimiter: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    Command,
    Parameter,
    Arithmetic(usize),
    Bracketed(BracketScope, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BracketScope {
    Arithmetic,
    AssignmentSubscript,
}

#[derive(Default)]
enum CommandPrefix {
    #[default]
    None,
    Time,
    Coproc,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CommandWords {
    #[default]
    Start,
    Assignments,
    Arguments,
}

enum AssignmentPrefix<'a> {
    Subscript(&'a [u8]),
    Operator(&'a [u8]),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Compound {
    If,
    ForHeader,
    Loop,
    Brace,
    Subshell,
    WordParens(CommandWords),
    Test,
    Case(Case),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Subject,
    In,
    Pattern(Option<usize>),
    Body,
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Double,
    AnsiC,
    Backtick,
}

impl Quote {
    fn delimiter(self) -> u8 {
        match self {
            Self::Single | Self::AnsiC => b'\'',
            Self::Double => b'"',
            Self::Backtick => b'`',
        }
    }
}

struct Heredoc {
    delimiter: Vec<u8>,
    strip_tabs: bool,
    quoted: bool,
    matched_prefix: Option<usize>,
}

impl Heredoc {
    fn ends_at(
        &mut self,
        mut line: &[u8],
    ) -> bool {
        let folded = !self.quoted
            && !line
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count()
                .is_multiple_of(2);
        if folded {
            // An unquoted heredoc removes backslash-newline before testing
            // for its delimiter. The next physical line is still payload.
            line = &line[..line.len() - 1];
        }
        if self.strip_tabs && self.matched_prefix == Some(0) {
            let non_tab = line.iter().take_while(|&&byte| byte == b'\t').count();
            line = &line[non_tab..];
        }
        let matched = self.matched_prefix.and_then(|start| {
            self.delimiter[start..]
                .starts_with(line)
                .then_some(start + line.len())
        });
        self.matched_prefix = if folded { matched } else { Some(0) };
        !folded && matched == Some(self.delimiter.len())
    }
}

impl LineContext {
    fn can_accept_timestamp(&self) -> bool {
        !self.uncertain
            && self.outer_contexts.is_empty()
            && !self.continued
            && self.current.quote.is_none()
            && self.current.heredocs.is_empty()
            && self.current.compounds.is_empty()
            && !self.current.function_name_pending
            && !self.needs_command
    }

    pub(super) fn timestamp(
        &mut self,
        raw_line: &[u8],
        marker: u8,
        format: BashHistoryFormat,
    ) -> bool {
        if self.uncertain {
            return false;
        }
        // Before the first timestamp, Lines mode treats every physical line
        // as a separate command, even if it leaves a quote open.
        let plain_lines = format == BashHistoryFormat::Lines && !self.seen_timestamp;
        if (plain_lines || self.can_accept_timestamp())
            && is_bash_timestamp(raw_line, marker, format)
        {
            self.seen_timestamp = true;
            return true;
        }
        if !plain_lines {
            self.scan_line(strip_line_ending(raw_line));
        }
        false
    }

    pub(super) fn seen_timestamp(&self) -> bool {
        self.seen_timestamp
    }

    pub(super) fn tail_is_complete(&self) -> bool {
        self.can_accept_timestamp()
            && !self.current.redirect_operand_pending
            && !self.current.missing_heredoc_delimiter
    }

    fn scan_line(
        &mut self,
        line: &[u8],
    ) {
        if !self.current.in_heredoc {
            self.scan_command_line(line);
        } else if self.current.heredocs[0].ends_at(line) {
            self.current.heredocs.pop_front();
            self.current.in_heredoc = !self.current.heredocs.is_empty();
        }
    }

    fn enter_scope(
        &mut self,
        scope: Scope,
    ) -> bool {
        if self.outer_contexts.len() == MAX_NESTED_SCOPES {
            self.uncertain = true;
            return false;
        }
        // Quotes and parentheses inside an expansion belong to its own scope.
        self.outer_contexts.push(std::mem::take(&mut self.current));
        self.current.scope = scope;
        true
    }

    // Track the lexical constructs that can contain a line looking like a
    // timestamp. History is not a script, so this does not parse or run it.
    fn scan_command_line(
        &mut self,
        mut line: &[u8],
    ) {
        if !self.continued && self.current.quote.is_none() {
            self.current.command_words = CommandWords::Start;
            self.current.redirect_operand_pending = false;
            self.current.prefix = CommandPrefix::None;
        }
        self.continued = false;
        self.current.missing_heredoc_delimiter = false;
        let mut word_start = true;
        while let Some((&byte, rest)) = line.split_first() {
            if self.current.scope == Scope::Command && self.current.quote.is_none() {
                if byte == b'#' && word_start {
                    break;
                }
                if byte == b'\\' && rest.is_empty() {
                    self.continued = true;
                    break;
                }
                if self.current.redirect_operand_pending
                    && (!is_word_boundary(byte) || process_substitution_starts(line))
                {
                    self.current.redirect_operand_pending = false;
                    self.needs_command = false;
                } else if word_start
                    && let Some(assignment) = assignment_prefix(&self.current, line)
                {
                    self.needs_command = false;
                    self.current.prefix = CommandPrefix::None;
                    match assignment {
                        AssignmentPrefix::Subscript(subscript) => {
                            self.current.command_words = CommandWords::Arguments;
                            if !self
                                .enter_scope(Scope::Bracketed(BracketScope::AssignmentSubscript, 1))
                            {
                                return;
                            }
                            line = subscript;
                        }
                        AssignmentPrefix::Operator(operator) => {
                            self.current.command_words = CommandWords::Assignments;
                            line = operator;
                        }
                    }
                    word_start = false;
                    continue;
                } else if word_start && self.scan_command_word(line) {
                    if self.current.compounds.len() > MAX_COMPOUND_DEPTH {
                        self.uncertain = true;
                        return;
                    }
                    line = word_end(line);
                    word_start = false;
                    continue;
                }
            }
            line = rest;
            if byte == b'$'
                && matches!(self.current.quote, None | Some(Quote::Double))
                && let Some(rest) = line.strip_prefix(b"$")
            {
                // The second dollar belongs to the process ID expansion.
                line = rest;
                word_start = false;
                continue;
            }
            if let Some((scope, prefix_len)) = substitution_scope(byte, line, &self.current) {
                if !self.enter_scope(scope) {
                    return;
                }
                line = &line[prefix_len..];
                word_start = true;
                continue;
            }
            if let Some(quote) = self.current.quote {
                if byte == quote.delimiter() {
                    self.current.quote = None;
                } else if byte == b'\\' && !matches!(quote, Quote::Single) {
                    line = line.get(1..).unwrap_or_default();
                }
                word_start = false;
                continue;
            }
            if self.current.scope == Scope::Command && self.scan_case_pattern(byte) {
                word_start = is_word_boundary(byte);
                continue;
            }
            match byte {
                b'\\' => {
                    self.continued = line.is_empty();
                    line = line.get(1..).unwrap_or_default();
                }
                b'$' if line.starts_with(b"'") => {
                    line = &line[1..];
                    self.current.quote = Some(Quote::AnsiC);
                }
                b'\'' => self.current.quote = Some(Quote::Single),
                b'"' => self.current.quote = Some(Quote::Double),
                b'`' => self.current.quote = Some(Quote::Backtick),
                b'}' if self.current.scope == Scope::Parameter => {
                    self.current = self.outer_contexts.pop().unwrap();
                    word_start = false;
                    continue;
                }
                _ if self.current.scope == Scope::Parameter => {}
                byte if let Scope::Arithmetic(depth) = self.current.scope => match byte {
                    b'(' => self.current.scope = Scope::Arithmetic(depth + 1),
                    b')' if depth == 1 => {
                        self.current = self.outer_contexts.pop().unwrap();
                        word_start = false;
                        continue;
                    }
                    b')' => self.current.scope = Scope::Arithmetic(depth - 1),
                    _ => {}
                },
                byte if let Scope::Bracketed(kind, depth) = self.current.scope => match byte {
                    b'[' => self.current.scope = Scope::Bracketed(kind, depth + 1),
                    b']' if depth == 1 => {
                        self.current = self.outer_contexts.pop().unwrap();
                        if kind == BracketScope::AssignmentSubscript
                            && starts_assignment_operator(line)
                        {
                            self.current.command_words = CommandWords::Assignments;
                        }
                        word_start = false;
                        continue;
                    }
                    b']' => self.current.scope = Scope::Bracketed(kind, depth - 1),
                    _ => {}
                },
                _ if self.current.compounds.last() == Some(&Compound::Test) => {}
                b'=' | b'?' | b'*' | b'+' | b'@' | b'!'
                    if let Some(rest) = line.strip_prefix(b"(").and_then(after_empty_parens) =>
                {
                    line = rest;
                }
                b'(' if line.starts_with(b"(") => {
                    self.needs_command = false;
                    if word_start {
                        self.current.command_words = CommandWords::Start;
                    }
                    if !self.enter_scope(Scope::Arithmetic(2)) {
                        return;
                    }
                    line = &line[1..];
                }
                b'(' if let Some(rest) = after_empty_parens(line) => {
                    // A function header can end before its body starts.
                    line = rest;
                    self.current.command_words = CommandWords::Start;
                    self.needs_command = true;
                }
                b'(' => {
                    self.needs_command = false;
                    if self.current.compounds.len() == MAX_COMPOUND_DEPTH {
                        self.uncertain = true;
                        return;
                    }
                    let compound =
                        if word_start && self.current.command_words == CommandWords::Start {
                            Compound::Subshell
                        } else {
                            let resume = match self.current.command_words {
                                CommandWords::Assignments => CommandWords::Assignments,
                                _ => CommandWords::Arguments,
                            };
                            Compound::WordParens(resume)
                        };
                    self.current.compounds.push(compound);
                    self.current.command_words = CommandWords::Start;
                }
                b')' if let Some(Compound::WordParens(resume)) = self.current.compounds.last() => {
                    self.current.command_words = *resume;
                    self.current.compounds.pop();
                }
                b')' if self.current.compounds.last() == Some(&Compound::Subshell) => {
                    self.current.command_words = CommandWords::Start;
                    self.current.compounds.pop();
                }
                b')' if self.current.compounds.is_empty() && !self.outer_contexts.is_empty() => {
                    self.current = self.outer_contexts.pop().unwrap();
                    word_start = false;
                    continue;
                }
                b'<' if line.starts_with(b"<") && !line.starts_with(b"<<") => {
                    let (heredoc, rest) = heredoc_delimiter(&line[1..]);
                    let missing_delimiter = heredoc.is_none();
                    self.current.start_redirection(missing_delimiter);
                    if let Some(heredoc) = heredoc {
                        if self.current.heredocs.len() == MAX_PENDING_HEREDOCS {
                            self.uncertain = true;
                            return;
                        }
                        self.current.heredocs.push_back(heredoc);
                        self.needs_command = false;
                    } else {
                        self.current.missing_heredoc_delimiter = true;
                    }
                    line = rest;
                }
                b'<' | b'>' | b'&' if let Some(rest) = redirect_suffix(byte, line) => {
                    self.current.start_redirection(true);
                    line = rest;
                }
                b'|' | b'&' => {
                    let doubled = matches!(
                        (byte, line.first()),
                        (b'|', Some(b'|' | b'&')) | (b'&', Some(b'&'))
                    );
                    self.needs_command = byte == b'|' || doubled;
                    line = &line[usize::from(doubled)..];
                    self.current.command_words = CommandWords::Start;
                }
                b';' => {
                    self.current.command_words = CommandWords::Start;
                    if let Some(compound @ Compound::Case(Case::Body)) =
                        self.current.compounds.last_mut()
                    {
                        for suffix in [b";&".as_slice(), b";", b"&"] {
                            if let Some(rest) = line.strip_prefix(suffix) {
                                *compound = Compound::Case(Case::Pattern(None));
                                line = rest;
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
            word_start = is_word_boundary(byte);
        }
        self.current.in_heredoc =
            !self.current.heredocs.is_empty() && self.current.quote.is_none() && !self.continued;
    }

    // Recognize reserved words only where Bash can start a command. Quoted
    // words and arguments such as `echo if` cannot open or close a compound.
    fn scan_command_word(
        &mut self,
        line: &[u8],
    ) -> bool {
        let rest = word_end(line);
        let word = &line[..line.len() - rest.len()];
        if word.is_empty() {
            return false;
        }
        self.needs_command = false;
        let compound = self.current.compounds.last_mut();
        match compound {
            Some(Compound::Case(case @ Case::Subject)) => {
                *case = Case::In;
                return false;
            }
            Some(Compound::Case(case @ Case::In)) if word == b"in" => {
                *case = Case::Pattern(None);
                return true;
            }
            Some(Compound::Case(Case::Pattern(None))) if word == b"esac" => {
                self.current.compounds.pop();
                self.current.command_words = CommandWords::Arguments;
                return true;
            }
            Some(Compound::Case(Case::Pattern(_)) | Compound::WordParens(_)) => return false,
            Some(Compound::Test) => {
                if word == b"]]" {
                    self.current.compounds.pop();
                    self.current.command_words = CommandWords::Start;
                }
                return word == b"]]";
            }
            _ => {}
        }
        if self.current.function_name_pending {
            self.current.function_name_pending = false;
            self.needs_command = true;
            return true;
        }
        match std::mem::take(&mut self.current.prefix) {
            CommandPrefix::Time if word == b"-p" => {
                self.current.prefix = CommandPrefix::Time;
                return true;
            }
            CommandPrefix::Time if word == b"--" => return true,
            CommandPrefix::Coproc if !opens_compound(word) => {
                let rest = rest.trim_ascii_start();
                let next = word_end(rest);
                if rest.starts_with(b"(") || opens_compound(&rest[..rest.len() - next.len()]) {
                    return true;
                }
            }
            _ => {}
        }
        if std::mem::replace(&mut self.current.command_words, CommandWords::Arguments)
            != CommandWords::Start
        {
            return false;
        }
        let compound = self.current.compounds.last_mut();
        match word {
            b"if" => self.current.compounds.push(Compound::If),
            b"while" | b"until" => self.current.compounds.push(Compound::Loop),
            b"for" | b"select" => self.current.compounds.push(Compound::ForHeader),
            b"{" if let Some(header @ Compound::ForHeader) = compound => {
                // A brace body replaces the loop's `do ... done` form.
                *header = Compound::Brace;
            }
            b"{" => self.current.compounds.push(Compound::Brace),
            b"[[" => self.current.compounds.push(Compound::Test),
            b"case" => self.current.compounds.push(Compound::Case(Case::Subject)),
            b"fi" if matches!(compound, Some(Compound::If)) => {
                self.current.compounds.pop();
                return true;
            }
            b"done" if matches!(compound, Some(Compound::Loop)) => {
                self.current.compounds.pop();
                return true;
            }
            b"}" if matches!(compound, Some(Compound::Brace)) => {
                self.current.compounds.pop();
                return true;
            }
            b"esac" if matches!(compound, Some(Compound::Case(Case::Body))) => {
                self.current.compounds.pop();
                return true;
            }
            b"then" | b"elif" | b"else" if matches!(compound, Some(Compound::If)) => {}
            b"do" if let Some(header @ Compound::ForHeader) = compound => {
                *header = Compound::Loop;
            }
            b"do" if matches!(compound, Some(Compound::Loop)) => {}
            b"function" => self.current.function_name_pending = true,
            b"time" => self.current.prefix = CommandPrefix::Time,
            b"coproc" => self.current.prefix = CommandPrefix::Coproc,
            b"!" if !rest.starts_with(b"(") => {}
            _ => return false,
        }
        self.current.command_words = if matches!(word, b"for" | b"select" | b"[[") {
            CommandWords::Arguments
        } else {
            CommandWords::Start
        };
        true
    }

    fn scan_case_pattern(
        &mut self,
        byte: u8,
    ) -> bool {
        let Some(Compound::Case(case @ Case::Pattern(_))) = self.current.compounds.last_mut()
        else {
            return false;
        };
        let Case::Pattern(depth) = *case else {
            unreachable!();
        };
        *case = match (byte, depth) {
            (b')', None | Some(0)) => {
                self.current.command_words = CommandWords::Start;
                Case::Body
            }
            (b'(', Some(depth)) => Case::Pattern(Some(depth + 1)),
            (b')', Some(depth)) => Case::Pattern(Some(depth - 1)),
            (b' ' | b'\t', _) => *case,
            (_, None) => Case::Pattern(Some(0)),
            _ => *case,
        };
        // Quotes and escapes can contain literal pattern delimiters.
        matches!(byte, b'(' | b')' | b'|' | b'<' | b'>' | b'&' | b';')
    }
}

impl LexicalContext {
    fn start_redirection(
        &mut self,
        operand_pending: bool,
    ) {
        // The target is a word, and a leading redirection also rules out a
        // reserved word as the command name.
        self.command_words = CommandWords::Arguments;
        self.prefix = CommandPrefix::None;
        self.redirect_operand_pending = operand_pending;
    }
}

fn redirect_suffix(
    byte: u8,
    line: &[u8],
) -> Option<&[u8]> {
    let len = match (byte, line) {
        (b'<', [b'<', b'<', ..]) | (b'&', [b'>', b'>', ..]) => 2,
        (b'<', [b'&' | b'>', ..]) | (b'>', [b'>' | b'|' | b'&', ..]) | (b'&', [b'>', ..]) => 1,
        (b'<' | b'>', _) => 0,
        _ => return None,
    };
    Some(&line[len..])
}

fn process_substitution_starts(line: &[u8]) -> bool {
    matches!(line, [b'<' | b'>', b'(', ..])
}

fn opens_compound(word: &[u8]) -> bool {
    matches!(
        word,
        b"if" | b"while" | b"until" | b"for" | b"select" | b"{" | b"[[" | b"case"
    )
}

fn word_end(line: &[u8]) -> &[u8] {
    line.iter()
        .position(|&byte| is_word_boundary(byte))
        .map_or(&[], |end| &line[end..])
}

fn assignment_prefix<'a>(
    context: &LexicalContext,
    line: &'a [u8],
) -> Option<AssignmentPrefix<'a>> {
    if context.command_words == CommandWords::Arguments
        || context.function_name_pending
        || matches!(
            context.compounds.last(),
            Some(
                Compound::Case(Case::Subject | Case::In | Case::Pattern(_))
                    | Compound::Test
                    | Compound::WordParens(_)
                    | Compound::ForHeader
            )
        )
    {
        return None;
    }
    let (&first, rest) = line.split_first()?;
    if first != b'_' && !first.is_ascii_alphabetic() {
        return None;
    }
    let name_end = rest
        .iter()
        .position(|&byte| byte != b'_' && !byte.is_ascii_alphanumeric())?;
    // Bash reads a named subscript before looking for redirects while the
    // command name is still pending, even after earlier assignments.
    let suffix = &rest[name_end..];
    if let Some(subscript) = suffix.strip_prefix(b"[") {
        return Some(AssignmentPrefix::Subscript(subscript));
    }
    starts_assignment_operator(suffix).then_some(AssignmentPrefix::Operator(suffix))
}

fn starts_assignment_operator(line: &[u8]) -> bool {
    matches!(line, [b'=', ..] | [b'+', b'=', ..])
}

fn substitution_scope(
    byte: u8,
    line: &[u8],
    context: &LexicalContext,
) -> Option<(Scope, usize)> {
    match (byte, line, context.scope, context.quote) {
        (b'$', [b'{', ..], _, None | Some(Quote::Double)) => Some((Scope::Parameter, 1)),
        (b'$', [b'(', b'(', ..], _, None | Some(Quote::Double)) => Some((Scope::Arithmetic(2), 2)),
        (b'$', [b'[', ..], _, None | Some(Quote::Double)) => {
            Some((Scope::Bracketed(BracketScope::Arithmetic, 1), 1))
        }
        (b'$', [b'(', ..], _, None | Some(Quote::Double))
        | (b'<' | b'>', [b'(', ..], Scope::Command, None) => Some((Scope::Command, 1)),
        _ => None,
    }
}

fn is_word_boundary(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t' | b'|' | b'&' | b';' | b'(' | b')' | b'<' | b'>'
    )
}

fn after_empty_parens(line_after_open: &[u8]) -> Option<&[u8]> {
    let blanks = line_after_open
        .iter()
        .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
        .count();
    line_after_open[blanks..].strip_prefix(b")")
}

fn heredoc_delimiter(mut line: &[u8]) -> (Option<Heredoc>, &[u8]) {
    let strip_tabs = line.starts_with(b"-");
    if strip_tabs {
        line = &line[1..];
    }
    line = line.trim_ascii_start();
    if line.starts_with(b"#") {
        return (None, line);
    }
    let mut delimiter = Vec::new();
    let mut quote = None;
    let mut quoted = false;
    let mut has_word = false;
    while let Some((&byte, rest)) = line.split_first() {
        if quote.is_none() && is_word_boundary(byte) {
            break;
        }
        line = rest;
        has_word = true;
        match (quote, byte) {
            (None, b'$') if line.starts_with(b"'") => {
                quoted = true;
                line = append_ansi_c_quote(&mut delimiter, &line[1..]);
            }
            (None, b'$') if line.starts_with(b"\"") => {
                // Use the source delimiter without looking up shell
                // translations.
                quoted = true;
                quote = Some(b'"');
                line = &line[1..];
            }
            (None, b'\'' | b'"') => {
                quote = Some(byte);
                quoted = true;
            }
            (Some(open), _) if open == byte => quote = None,
            (None | Some(b'"'), b'\\') => {
                let Some((&escaped, rest)) = line.split_first() else {
                    break;
                };
                if quote.is_none() || matches!(escaped, b'$' | b'`' | b'"' | b'\\') {
                    quoted = true;
                    delimiter.push(escaped);
                    line = rest;
                } else {
                    delimiter.push(byte);
                }
            }
            _ => delimiter.push(byte),
        }
    }
    (
        has_word.then_some(Heredoc {
            delimiter,
            strip_tabs,
            quoted,
            matched_prefix: Some(0),
        }),
        line,
    )
}

fn append_ansi_c_quote<'a>(
    delimiter: &mut Vec<u8>,
    line: &'a [u8],
) -> &'a [u8] {
    let mut end = 0;
    while let Some(&byte) = line.get(end) {
        if byte == b'\'' {
            break;
        }
        end += if byte == b'\\' && end + 1 < line.len() {
            2
        } else {
            1
        };
    }
    let (mut quoted, rest) = line.split_at(end);
    let start = delimiter.len();
    while let Some((&byte, remaining)) = quoted.split_first() {
        quoted = remaining;
        if byte == b'\\' {
            quoted = append_ansi_c_escape(delimiter, quoted);
        } else {
            delimiter.push(byte);
        }
    }
    // Bash cannot store NUL in a word. It drops the rest of this quoted
    // segment but keeps any following segments of the delimiter.
    if let Some(nul) = delimiter[start..].iter().position(|&byte| byte == 0) {
        delimiter.truncate(start + nul);
    }
    rest.strip_prefix(b"'").unwrap_or(rest)
}

fn append_ansi_c_escape<'a>(
    delimiter: &mut Vec<u8>,
    line: &'a [u8],
) -> &'a [u8] {
    let Some((&escape, rest)) = line.split_first() else {
        delimiter.push(b'\\');
        return line;
    };
    let decoded = match escape {
        b'a' => 7,
        b'b' => 8,
        b'e' | b'E' => 27,
        b'f' => 12,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'v' => 11,
        b'\\' | b'\'' | b'"' | b'?' => escape,
        b'c' if rest.first().is_some_and(u8::is_ascii) => {
            let control = rest[0];
            delimiter.push(if control == b'?' {
                127
            } else {
                control.to_ascii_uppercase() & 31
            });
            return &rest[if rest.starts_with(b"\\\\") { 2 } else { 1 }..];
        }
        b'0'..=b'7' => {
            let (value, rest) = escape_digits(line, 8, 3);
            delimiter.push(value as u8);
            return rest;
        }
        b'x' | b'u' | b'U' => {
            let max_digits = match escape {
                b'x' => 2,
                b'u' => 4,
                _ => 8,
            };
            let (value, remaining) = escape_digits(rest, 16, max_digits);
            if remaining.len() != rest.len() {
                if escape == b'x' {
                    delimiter.push(value as u8);
                    return remaining;
                }
                if let Some(character) = char::from_u32(value) {
                    delimiter.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
                    return remaining;
                }
            }
            delimiter.push(b'\\');
            return line;
        }
        _ => {
            delimiter.push(b'\\');
            return line;
        }
    };
    delimiter.push(decoded);
    rest
}

fn escape_digits(
    mut line: &[u8],
    radix: u32,
    max_digits: usize,
) -> (u32, &[u8]) {
    let mut value = 0;
    for _ in 0..max_digits {
        let Some((&byte, rest)) = line.split_first() else {
            break;
        };
        let Some(digit) = char::from(byte).to_digit(radix) else {
            break;
        };
        value = value * radix + digit;
        line = rest;
    }
    (value, line)
}

pub(super) fn timestamped_tail_start(
    file: &mut File,
    offset: u64,
    tail: &[u8],
    marker: u8,
    format: BashHistoryFormat,
) -> io::Result<usize> {
    file.rewind()?;
    let mut prefix = BufReader::new(file.take(offset));
    let mut context = LineContext::default();
    if format == BashHistoryFormat::Lines {
        // Before the first timestamp, Bash stored one command per line.
        // Skip those lines without buffering them, even if one is very long.
        if !advance_to_first_timestamp(&mut prefix, marker)? {
            return Ok(if prefix.get_ref().limit() == 0 {
                0
            } else {
                tail.len()
            });
        }
        context.seen_timestamp = true;
    }
    let mut line = Vec::new();
    // The tail can start inside a heredoc. Recover the context through the
    // first full line, without retaining old commands or growing the line
    // buffer indefinitely for a damaged history file.
    while (&mut prefix)
        .take(2 * MAX_HISTORY_BYTES)
        .read_until(b'\n', &mut line)?
        != 0
    {
        if !line.ends_with(b"\n") {
            return Ok(tail.len());
        }
        context.timestamp(&line, marker, format);
        line.clear();
    }
    if prefix.get_ref().limit() != 0 {
        return Ok(tail.len());
    }

    let mut offset = 0;
    for line in tail.split_inclusive(|&byte| byte == b'\n') {
        if context.timestamp(line, marker, format) {
            break;
        }
        offset += line.len();
    }
    Ok(offset)
}

fn advance_to_first_timestamp(
    prefix: &mut impl BufRead,
    marker: u8,
) -> io::Result<bool> {
    let mut byte = [0];
    while prefix.read(&mut byte)? != 0 {
        if byte[0] == marker && marker != b'\n' {
            let mut saw_digit = false;
            while prefix.read(&mut byte)? != 0 && byte[0].is_ascii_digit() {
                saw_digit = true;
            }
            if byte[0] == b'\r' && prefix.read(&mut byte)? == 0 {
                return Ok(false);
            }
            if saw_digit && byte[0] == b'\n' {
                return Ok(true);
            }
        }
        if byte[0] != b'\n' {
            prefix.skip_until(b'\n')?;
        }
    }
    Ok(false)
}

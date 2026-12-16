use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;

use super::BashHistoryFormat;
use super::MAX_HISTORY_BYTES;
use super::is_bash_timestamp;
use super::strip_line_ending;

const MAX_PREFIX_SCAN_BYTES: u64 = 16 * MAX_HISTORY_BYTES;
// Bash's parser has 16 pending heredoc slots per command.
const MAX_PENDING_HEREDOCS: usize = 16;
// Keep lexical state bounded even when a damaged file never closes a
// substitution.
const MAX_SUBSTITUTIONS: usize = 1024;

#[derive(Default)]
pub(super) struct LineContext {
    current: LexicalContext,
    outer_contexts: Vec<LexicalContext>,
    continued: bool,
    trailing_pipeline: bool,
    uncertain: bool,
}

#[derive(Default)]
struct LexicalContext {
    scope: Scope,
    quote: Option<Quote>,
    paren_depth: usize,
    arithmetic_depth: usize,
    heredocs: VecDeque<Heredoc>,
    in_heredoc: bool,
    missing_heredoc_delimiter: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    Command,
    Parameter,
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
            && self.current.arithmetic_depth == 0
            && self.current.heredocs.is_empty()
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
        if self.can_accept_timestamp() && is_bash_timestamp(raw_line, marker, format) {
            return true;
        }
        self.scan_line(strip_line_ending(raw_line));
        false
    }

    pub(super) fn tail_is_complete(&self) -> bool {
        self.can_accept_timestamp()
            && !self.current.missing_heredoc_delimiter
            && !self.trailing_pipeline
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

    // Track the lexical constructs that can contain a line looking like a
    // timestamp. History is not a script, so this does not parse or run it.
    fn scan_command_line(
        &mut self,
        mut line: &[u8],
    ) {
        self.continued = false;
        self.trailing_pipeline = false;
        self.current.missing_heredoc_delimiter = false;
        let mut word_start = true;
        while let Some((&byte, rest)) = line.split_first() {
            line = rest;
            if byte == b'$'
                && matches!(self.current.quote, None | Some(Quote::Double))
                && self.current.arithmetic_depth == 0
            {
                if let Some(rest) = line.strip_prefix(b"$") {
                    // The second dollar belongs to the process ID expansion.
                    line = rest;
                    word_start = false;
                    continue;
                }
                if let Some(scope) = substitution_scope(line) {
                    if self.outer_contexts.len() == MAX_SUBSTITUTIONS {
                        self.uncertain = true;
                        return;
                    }
                    // Quotes inside a substitution belong to it. In particular,
                    // a quote in "${var:-"word"}" does not close the outer
                    // quote.
                    self.outer_contexts.push(std::mem::take(&mut self.current));
                    self.current.scope = scope;
                    line = &line[1..];
                    word_start = true;
                    continue;
                }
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
            if self.current.arithmetic_depth != 0 {
                match byte {
                    b'(' => self.current.arithmetic_depth += 1,
                    b')' => self.current.arithmetic_depth -= 1,
                    _ => {}
                }
                continue;
            }
            let in_parameter = self.current.scope == Scope::Parameter;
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
                b'}' if in_parameter => {
                    self.current = self.outer_contexts.pop().unwrap();
                    word_start = false;
                    continue;
                }
                b'$' if in_parameter && line.starts_with(b"((") => {
                    line = &line[2..];
                    self.current.arithmetic_depth = 2;
                }
                _ if in_parameter => {}
                b'#' if word_start => break,
                b'(' if line.starts_with(b"(") => {
                    line = &line[1..];
                    self.current.arithmetic_depth = 2;
                }
                b'(' if !self.outer_contexts.is_empty() => self.current.paren_depth += 1,
                b')' if self.current.paren_depth != 0 => self.current.paren_depth -= 1,
                b')' if !self.outer_contexts.is_empty() => {
                    self.current = self.outer_contexts.pop().unwrap();
                    word_start = false;
                    continue;
                }
                b'>' if line.starts_with(b"|") => line = &line[1..], // Clobber redirection.
                b'|' => {
                    line = line
                        .strip_prefix(b"&")
                        .or_else(|| line.strip_prefix(b"|"))
                        .unwrap_or(line);
                    let blanks = line
                        .iter()
                        .take_while(|&&byte| matches!(byte, b' ' | b'\t'));
                    let rest = &line[blanks.count()..];
                    if rest.is_empty() || rest.starts_with(b"#") {
                        self.trailing_pipeline = true;
                        break;
                    }
                }
                b'<' if line.starts_with(b"<<") => line = &line[2..], // Here-string.
                b'<' if line.starts_with(b"<") => {
                    let (heredoc, rest) = heredoc_delimiter(&line[1..]);
                    if heredoc.is_some() && self.current.heredocs.len() == MAX_PENDING_HEREDOCS {
                        self.uncertain = true;
                        return;
                    }
                    self.current.missing_heredoc_delimiter |= heredoc.is_none();
                    self.current.heredocs.extend(heredoc);
                    line = rest;
                }
                _ => {}
            }
            word_start = is_word_boundary(byte);
        }
        self.current.in_heredoc =
            !self.current.heredocs.is_empty() && self.current.quote.is_none() && !self.continued;
    }
}

fn substitution_scope(line: &[u8]) -> Option<Scope> {
    if line.starts_with(b"{") {
        Some(Scope::Parameter)
    } else if line.starts_with(b"(") && !line.starts_with(b"((") {
        Some(Scope::Command)
    } else {
        None
    }
}

fn is_word_boundary(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t' | b'|' | b'&' | b';' | b'(' | b')' | b'<' | b'>'
    )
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
    // Without the prefix, the first apparent timestamp could be payload.
    // Decline the import when recovering context would exceed the I/O budget.
    if offset > MAX_PREFIX_SCAN_BYTES {
        return Ok(tail.len());
    }
    file.rewind()?;
    let mut prefix = BufReader::new(file.take(offset));
    let mut context = LineContext::default();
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

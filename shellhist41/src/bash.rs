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

#[derive(Default)]
pub(super) struct LineContext {
    quote: Option<Quote>,
    continued: bool,
    arithmetic_depth: usize,
    heredocs: VecDeque<Heredoc>,
    in_heredoc: bool,
    uncertain: bool,
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Escaped(u8),
}

impl Quote {
    fn delimiter(self) -> u8 {
        match self {
            Self::Single => b'\'',
            Self::Escaped(delimiter) => delimiter,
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
    pub(super) fn timestamp(
        &mut self,
        raw_line: &[u8],
        marker: u8,
        format: BashHistoryFormat,
    ) -> bool {
        if self.uncertain {
            return false;
        }
        if self.quote.is_none()
            && !self.continued
            && self.arithmetic_depth == 0
            && self.heredocs.is_empty()
            && is_bash_timestamp(raw_line, marker, format)
        {
            return true;
        }
        let line = strip_line_ending(raw_line);
        if self.in_heredoc {
            self.scan_heredoc_body(line);
        } else {
            self.scan_command_line(line);
        }
        false
    }

    fn scan_heredoc_body(
        &mut self,
        line: &[u8],
    ) {
        if self.heredocs[0].ends_at(line) {
            self.heredocs.pop_front();
            self.in_heredoc = !self.heredocs.is_empty();
        }
    }

    // Track the lexical constructs that can contain a line looking like a
    // timestamp. History is not a script, so this does not parse or run it.
    fn scan_command_line(
        &mut self,
        mut line: &[u8],
    ) {
        self.continued = false;
        let mut word_start = true;
        while let Some((&byte, rest)) = line.split_first() {
            line = rest;
            if let Some(quote) = self.quote {
                if byte == quote.delimiter() {
                    self.quote = None;
                } else if byte == b'\\' && matches!(quote, Quote::Escaped(_)) {
                    line = line.get(1..).unwrap_or_default();
                }
                continue;
            }
            if self.arithmetic_depth != 0 {
                match byte {
                    b'(' => self.arithmetic_depth += 1,
                    b')' => self.arithmetic_depth -= 1,
                    _ => {}
                }
                continue;
            }
            match byte {
                b'#' if word_start => break,
                b'\\' => {
                    self.continued = line.is_empty();
                    line = line.get(1..).unwrap_or_default();
                }
                b'$' if line.starts_with(b"'") => {
                    line = &line[1..];
                    self.quote = Some(Quote::Escaped(b'\''));
                }
                b'\'' => self.quote = Some(Quote::Single),
                b'"' | b'`' => self.quote = Some(Quote::Escaped(byte)),
                b'(' if line.starts_with(b"(") => {
                    line = &line[1..];
                    self.arithmetic_depth = 2;
                }
                b'<' if line.starts_with(b"<<") => line = &line[2..], // Here-string.
                b'<' if line.starts_with(b"<") => {
                    let (heredoc, rest) = heredoc_delimiter(&line[1..]);
                    if heredoc.is_some() && self.heredocs.len() == MAX_PENDING_HEREDOCS {
                        self.uncertain = true;
                        return;
                    }
                    self.heredocs.extend(heredoc);
                    line = rest;
                }
                _ => {}
            }
            word_start = is_word_boundary(byte);
        }
        self.in_heredoc = !self.heredocs.is_empty() && self.quote.is_none() && !self.continued;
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

//! Best-effort plain-text HTTP and HTTPS URL detection for hovered or clicked
//! terminal lines.
//!
//! Scanning runs on demand over retained grid or snapshot rows without storing
//! URL or wrap-provenance state in the parser or grid:
//! - Only ASCII `http://` and `https://` URLs are matched. Any non-ASCII token
//!   character inside a candidate rejects the whole token to avoid spoofing.
//! - Explicit `OSC 8` hyperlinks and `SGR 8` hidden cells act as barriers, so
//!   `OSC 8` links always take precedence and hidden text never splices URLs.
//! - Retained soft-wrapped rows are joined up to `MAX_URI_BYTES` and rejected
//!   when cut off at a viewport or scan-window boundary.
//! - Explicit non-goals (relying on the `OpenLink` confirmation modal as the
//!   safety net): reconstructing rectangular `DECSLRM` margin wraps,
//!   auto-detecting plain-text URLs inside `OSC 66` scaled text, and tracking
//!   evicted or cleared predecessors.

use std::net::Ipv6Addr;
use std::ops::Range;

use font41::attrs::CellAttrs;
use osc41::hyperlink::MAX_URI_BYTES;
use smol_str::SmolStr;

use crate::CellMeta;
use crate::LineAttr;
use crate::Row;
use crate::RowSnapshot;
use crate::Screen;
use crate::TermSnapshot;
use crate::Terminal;
use crate::TextSlice;
use crate::screen::row::RowSpaces;
use crate::screen::row::RowText;
use crate::selection::rendered_row_ref;

/// Maximum wrapped rows walked in one direction even when rows contribute zero
/// logical bytes.
const MAX_WRAPPED_SCAN_ROWS: usize = MAX_URI_BYTES + 1;

/// Visible column range `[start_col, end_col)` on `screen_row` belonging to a
/// detected plain-text URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredUrlRow {
    pub screen_row: u32,
    pub start_col: u32,
    pub end_col: u32,
}

/// A detected plain-text URL and the visible row spans to underline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredUrl {
    pub url: String,
    pub rows: Vec<HoveredUrlRow>,
}

/// Return whether `url` uses an openable `http://` or `https://` scheme with
/// a non-empty remainder.
pub fn is_openable_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, rest)| {
        !rest.is_empty()
            && (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
    })
}

/// Find all plain-text `http://` and `https://` URLs in `text`, returning
/// byte ranges into `text`.
pub fn find_urls_in_text(text: &str) -> Vec<Range<usize>> {
    find_urls_in_text_bounded(text, false, false)
}

fn find_urls_in_text_bounded(
    text: &str,
    truncated_before: bool,
    truncated_after: bool,
) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut urls = Vec::new();
    // When the left scan window was capped, any candidate in the leading
    // delimiter-free token could be a suffix of a URL that started before
    // byte 0 (for example `https://a/?to=https://b`).
    let safe_start = if truncated_before {
        scan_url_end(text, 0)
    } else {
        0
    };
    let mut pos = safe_start;
    // Reuse the balanced scan end across consecutive rejected schemes inside
    // the same delimiter-free segment when no intervening closing delimiter
    // can terminate a later scan early, keeping repeated schemes linear in
    // `text.len()`.
    let mut cached_scan_from = safe_start;
    let mut cached_raw_end = safe_start;
    let mut cached_first_open: Option<usize> = None;
    let mut cached_no_close = true;
    let mut cached_stop_at_quote = false;
    let mut cached_last_non_ascii: Option<usize> = None;
    let mut left_barriers = LeftBarrierTracker::new(text);

    while pos < bytes.len() {
        let Some(rel) = find_next_scheme_colon(&bytes[pos..]) else {
            break;
        };
        let colon = pos + rel;
        let Some(start) = scheme_start_before_colon(text, colon) else {
            pos = colon + 3;
            continue;
        };

        let after_scheme = colon + 3;
        // When matched explicit wrapper delimiters (quotes, backticks, angle
        // brackets, or braces) surround the URL, respect the closing delimiter
        // so valid URL characters like `)` or `]` inside quoted URLs are
        // preserved instead of splitting the URL early.
        let (raw_end, explicit_barrier, has_non_ascii) = if let Some(explicit) =
            scan_explicit_delimited_end(text, start, after_scheme, truncated_after)
        {
            (
                explicit.end,
                explicit.has_barrier,
                !text[after_scheme..explicit.end].is_ascii(),
            )
        } else {
            // When an opening `'` directly precedes the scheme (for example
            // `['https://one.test/a','https://two.test/b']`), stop scanning at
            // the matching closing `'` so adjacent single-quoted URLs stay
            // separate while unquoted URLs keep apostrophes in paths and
            // queries.
            let stop_at_quote = start > 0 && bytes[start - 1] == b'\'';
            let can_reuse_scan = after_scheme >= cached_scan_from
                && after_scheme < cached_raw_end
                && cached_stop_at_quote == stop_at_quote
                && (cached_no_close || cached_first_open.is_none_or(|open| after_scheme <= open));
            if !can_reuse_scan {
                let scan = scan_url_end_balanced(text, after_scheme, stop_at_quote);
                cached_scan_from = after_scheme;
                cached_raw_end = scan.end;
                cached_first_open = scan.first_open;
                cached_no_close = !scan.saw_close;
                cached_stop_at_quote = stop_at_quote;
                cached_last_non_ascii = text[after_scheme..scan.end]
                    .bytes()
                    .rposition(|b| !b.is_ascii())
                    .map(|rel| after_scheme + rel);
            }
            (
                cached_raw_end,
                false,
                cached_last_non_ascii.is_some_and(|idx| idx >= after_scheme),
            )
        };
        let has_left_barrier = left_barriers.has_barrier_before(start);

        // Reject the whole span when the bounded scan window cut it off or
        // when an explicit OSC 8 link or SGR 8 hidden barrier (`\0`) splits it.
        if start < safe_start
            || (truncated_after && raw_end == bytes.len())
            || has_left_barrier
            || explicit_barrier
            || bytes.get(raw_end) == Some(&0)
        {
            pos = raw_end;
            continue;
        }

        // Plain-text URL detection is ASCII-only so non-ASCII hostnames,
        // combining marks, and invisible spoofing characters are rejected in
        // full instead of truncating into a misleading ASCII prefix.
        if has_non_ascii {
            pos = raw_end;
            continue;
        }
        // Reject unquoted authorities where an unmatched `)` precedes `@host`
        // (for example `https://dev.local:12)34@prod.test/path`) or reaches a
        // truncated right boundary so userinfo is not truncated into a
        // different host.
        if let Some(skip_to) =
            unmatched_close_splits_userinfo(text, after_scheme, raw_end, truncated_after)
        {
            pos = skip_to;
            continue;
        }

        let end = if has_matched_explicit_delimiters(text, start, raw_end) {
            raw_end
        } else {
            (trim_trailing_punctuation(&text[start..raw_end]) + start).max(after_scheme)
        };
        let candidate = &text[start..end];
        // Enforce MAX_URI_BYTES on the trimmed URL rather than its surrounding
        // token while advancing past `raw_end` so oversized URLs cannot expose
        // embedded schemes in their query or path.
        if candidate.len() > MAX_URI_BYTES {
            pos = raw_end;
            continue;
        }
        if has_valid_http_authority(candidate) {
            urls.push(start..end);
            pos = end.max(after_scheme);
        } else {
            pos = after_scheme;
        }
    }

    urls
}

/// Return the end of the enclosing token when `raw_end` stopped at an
/// unmatched `)` or `'` inside URL userinfo (before `@host`, or reaching a
/// truncated boundary with no `/`, `?`, or `#` seen yet), so the scanner never
/// truncates userinfo into a different host.
fn unmatched_close_splits_userinfo(
    text: &str,
    after_scheme: usize,
    raw_end: usize,
    truncated_after: bool,
) -> Option<usize> {
    let close = *text.as_bytes().get(raw_end)?;
    if !matches!(close, b')' | b'\'') || text[after_scheme..raw_end].contains(['/', '?', '#']) {
        return None;
    }
    let after = &text[raw_end + 1..];
    for (offset, ch) in after.char_indices() {
        if ch == '@' {
            return Some(scan_url_end(text, raw_end + 1 + offset));
        }
        if matches!(ch, '/' | '?' | '#') || !is_token_char(ch) {
            return None;
        }
    }
    (truncated_after && (close == b')' || !after.is_empty())).then_some(text.len())
}

fn find_next_scheme_colon(bytes: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 2 < bytes.len() {
        let rel = bytes[i..bytes.len() - 2].iter().position(|&b| b == b':')?;
        let colon = i + rel;
        if bytes[colon + 1] == b'/' && bytes[colon + 2] == b'/' {
            return Some(colon);
        }
        i = colon + 1;
    }
    None
}

fn scheme_start_before_colon(
    text: &str,
    colon: usize,
) -> Option<usize> {
    let prefix = &text.as_bytes()[..colon];
    let scheme_len = if prefix.len() >= 5 && prefix[colon - 5..].eq_ignore_ascii_case(b"https") {
        5
    } else if prefix.len() >= 4 && prefix[colon - 4..].eq_ignore_ascii_case(b"http") {
        4
    } else {
        return None;
    };
    let start = colon - scheme_len;
    if let Some(prev) = text[..start].chars().next_back()
        && is_disallowed_left_boundary(prev)
    {
        return None;
    }
    Some(start)
}

fn is_disallowed_left_boundary(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.' | '_')
}

fn scan_url_end(
    text: &str,
    start: usize,
) -> usize {
    let mut end = start;
    for (offset, ch) in text[start..].char_indices() {
        if !is_token_char(ch) {
            return start + offset;
        }
        end = start + offset + ch.len_utf8();
    }
    end
}

struct ExplicitScan {
    end: usize,
    has_barrier: bool,
}

/// If `start` is immediately preceded by an explicit non-paren/non-bracket
/// wrapper delimiter (`"`, `'`, `` ` ``, `<`, `{`) and a matching closing
/// delimiter terminates the token without intervening whitespace or non-token
/// delimiters, return the end offset and whether a `\0` barrier appeared inside
/// the token.
fn scan_explicit_delimited_end(
    text: &str,
    start: usize,
    after_scheme: usize,
    truncated_after: bool,
) -> Option<ExplicitScan> {
    let close = match text.as_bytes().get(start.checked_sub(1)?)? {
        b'"' => '"',
        b'\'' => '\'',
        b'`' => '`',
        b'<' => '>',
        b'{' => '}',
        _ => return None,
    };
    let mut has_barrier = false;
    let mut end = after_scheme;
    for (offset, ch) in text[after_scheme..].char_indices() {
        if ch == close {
            return Some(ExplicitScan {
                end: after_scheme + offset,
                has_barrier,
            });
        }
        if ch == '\0' {
            has_barrier = true;
            end = after_scheme + offset + 1;
            continue;
        }
        if !is_token_char(ch) {
            return None;
        }
        end = after_scheme + offset + ch.len_utf8();
    }
    (truncated_after && end == text.len()).then_some(ExplicitScan { end, has_barrier })
}

struct BalancedScan {
    end: usize,
    first_open: Option<usize>,
    saw_close: bool,
}

/// Scan forward from `start` until a non-token character, an unmatched
/// closing parenthesis or bracket, or (when `stop_at_quote` is set) a closing
/// single quote.
fn scan_url_end_balanced(
    text: &str,
    start: usize,
    stop_at_quote: bool,
) -> BalancedScan {
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut first_open = None;
    let mut saw_close = false;
    let mut end = start;
    for (offset, ch) in text[start..].char_indices() {
        match ch {
            '\'' if stop_at_quote => {
                return BalancedScan {
                    end: start + offset,
                    first_open,
                    saw_close,
                };
            }
            '(' => {
                first_open.get_or_insert(start + offset);
                paren_depth += 1;
            }
            ')' => {
                if paren_depth == 0 {
                    return BalancedScan {
                        end: start + offset,
                        first_open,
                        saw_close,
                    };
                }
                saw_close = true;
                paren_depth -= 1;
            }
            '[' => {
                first_open.get_or_insert(start + offset);
                bracket_depth += 1;
            }
            ']' => {
                if bracket_depth == 0 {
                    return BalancedScan {
                        end: start + offset,
                        first_open,
                        saw_close,
                    };
                }
                saw_close = true;
                bracket_depth -= 1;
            }
            _ if !is_token_char(ch) => {
                return BalancedScan {
                    end: start + offset,
                    first_open,
                    saw_close,
                };
            }
            _ => {}
        }
        end = start + offset + ch.len_utf8();
    }
    BalancedScan {
        end,
        first_open,
        saw_close,
    }
}

/// Tracks whether a `\0` barrier (OSC 8 link or SGR 8 hidden text) precedes a
/// candidate scheme inside the same delimiter-balanced token in a single
/// forward O(n) pass. Lines without any `\0` byte return `false` in O(1).
struct LeftBarrierTracker<'a> {
    text: &'a str,
    enabled: bool,
    cursor: usize,
    has_barrier: bool,
    scheme_state: u8,
    enclosing_url_depth: usize,
    single_quote: Option<(bool, bool)>,
    stack: Vec<(u8, bool, bool)>,
}

impl<'a> LeftBarrierTracker<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            enabled: text.as_bytes().contains(&0),
            cursor: 0,
            has_barrier: false,
            scheme_state: 0,
            enclosing_url_depth: 0,
            single_quote: None,
            stack: Vec::new(),
        }
    }

    fn reset_token(&mut self) {
        self.stack.clear();
        self.single_quote = None;
        self.has_barrier = false;
        self.scheme_state = 0;
        self.enclosing_url_depth = 0;
    }

    fn in_url_context(&self) -> bool {
        self.scheme_state == 3 || self.enclosing_url_depth > 0
    }

    fn pop_url_context(
        &mut self,
        saved_barrier: bool,
        saved_in_url: bool,
    ) {
        if saved_in_url {
            self.enclosing_url_depth = self.enclosing_url_depth.saturating_sub(1);
            self.has_barrier = self.has_barrier || saved_barrier;
            self.scheme_state = 3;
        } else {
            self.has_barrier = saved_barrier;
            self.scheme_state = 0;
        }
    }

    fn has_barrier_before(
        &mut self,
        target: usize,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if target > self.cursor {
            for ch in self.text[self.cursor..target].chars() {
                match ch {
                    '\0' => {
                        self.has_barrier = true;
                    }
                    '\'' => {
                        if let Some((saved_barrier, saved_in_url)) = self.single_quote.take() {
                            self.pop_url_context(saved_barrier, saved_in_url);
                        } else {
                            let in_url = self.in_url_context();
                            if in_url {
                                self.enclosing_url_depth += 1;
                            }
                            self.single_quote = Some((self.has_barrier, in_url));
                            self.scheme_state = 0;
                        }
                    }
                    '(' if self.single_quote.is_none() => {
                        let in_url = self.in_url_context();
                        if in_url {
                            self.enclosing_url_depth += 1;
                        }
                        self.stack.push((b'(', self.has_barrier, in_url));
                        self.scheme_state = 0;
                    }
                    '[' if self.single_quote.is_none() => {
                        let in_url = self.in_url_context();
                        if in_url {
                            self.enclosing_url_depth += 1;
                        }
                        self.stack.push((b'[', self.has_barrier, in_url));
                        self.scheme_state = 0;
                    }
                    ')' if self.single_quote.is_none() => {
                        if let Some((b'(', saved_barrier, saved_in_url)) =
                            self.stack.last().copied()
                        {
                            self.stack.pop();
                            self.pop_url_context(saved_barrier, saved_in_url);
                        } else {
                            self.reset_token();
                        }
                    }
                    ']' if self.single_quote.is_none() => {
                        if let Some((b'[', saved_barrier, saved_in_url)) =
                            self.stack.last().copied()
                        {
                            self.stack.pop();
                            self.pop_url_context(saved_barrier, saved_in_url);
                        } else {
                            self.reset_token();
                        }
                    }
                    _ if !is_token_char(ch) => {
                        self.reset_token();
                    }
                    _ if self.scheme_state < 3 => {
                        if ch.is_ascii() {
                            let _ = advance_scheme_prefilter(&mut self.scheme_state, &[ch as u8]);
                        } else {
                            self.scheme_state = 0;
                        }
                    }
                    _ => {}
                }
            }
            self.cursor = target;
        }
        self.has_barrier
    }
}

#[inline]
fn is_ascii_token_byte(b: u8) -> bool {
    b > b' '
        && b < 0x7F
        && !matches!(
            b,
            b'<' | b'>' | b'"' | b'`' | b'{' | b'}' | b'|' | b'^' | b'\\'
        )
}

fn is_token_char(ch: char) -> bool {
    if ch.is_ascii() {
        return is_ascii_token_byte(ch as u8);
    }
    if ch.is_whitespace() || ch.is_control() {
        return false;
    }
    !is_terminal_or_prose_delimiter(ch)
}

fn is_terminal_or_prose_delimiter(ch: char) -> bool {
    let code = ch as u32;
    // Box drawing, block elements, and Private Use Areas (Nerd Font icons,
    // Powerline glyphs, Kitty U+10EEEE placeholders).
    if matches!(
        code,
        0x2500..=0x257F
            | 0x2580..=0x259F
            | 0xE000..=0xF8FF
            | 0xF_0000..=0xF_FFFD
            | 0x10_0000..=0x10_FFFD
    ) {
        return true;
    }
    // Unicode domain-label separators (`\u{3002}`, `\u{FF0E}`, `\u{FF61}`) are
    // intentionally excluded so they remain non-ASCII token characters and
    // reject spoofing hostnames instead of truncating them.
    matches!(
        ch,
        '\u{2018}' // left single quotation mark
            | '\u{2019}' // right single quotation mark
            | '\u{201C}' // left double quotation mark
            | '\u{201D}' // right double quotation mark
            | '\u{00AB}' // left guillemet
            | '\u{00BB}' // right guillemet
            | '\u{3001}' // ideographic comma
            | '\u{3008}'..='\u{3011}' // CJK angle and lenticular brackets
            | '\u{3014}'..='\u{301B}' // CJK tortoise and square brackets
            | '\u{FF01}' // fullwidth exclamation mark
            | '\u{FF08}' // fullwidth left parenthesis
            | '\u{FF09}' // fullwidth right parenthesis
            | '\u{FF0C}' // fullwidth comma
            | '\u{FF1A}' // fullwidth colon
            | '\u{FF1B}' // fullwidth semicolon
            | '\u{FF1F}' // fullwidth question mark
            | '\u{FF3B}' // fullwidth left square bracket
            | '\u{FF3D}' // fullwidth right square bracket
            | '\u{FF5B}' // fullwidth left curly bracket
            | '\u{FF5D}' // fullwidth right curly bracket
            | '\u{FF62}'..='\u{FF64}' // halfwidth CJK brackets and comma
    )
}

/// Return whether matched explicit wrapper delimiters (such as quotes, angle
/// brackets, or parentheses) directly surround `text[start..raw_end]`,
/// establishing an unambiguous URL boundary so valid trailing URL punctuation
/// (for example `!` or `?`) is preserved.
fn has_matched_explicit_delimiters(
    text: &str,
    start: usize,
    raw_end: usize,
) -> bool {
    let Some(open) = text[..start].chars().next_back() else {
        return false;
    };
    let Some(close) = text[raw_end..].chars().next() else {
        return false;
    };
    matches!(
        (open, close),
        ('<', '>') | ('\'', '\'') | ('"', '"') | ('`', '`') | ('(', ')') | ('[', ']') | ('{', '}')
    )
}

fn trim_trailing_punctuation(raw: &str) -> usize {
    let bytes = raw.as_bytes();
    let mut end = bytes.len();
    let mut single_quotes: Option<usize> = None;
    while end > 0 {
        match bytes[end - 1] {
            b'.' | b',' | b':' | b';' | b'!' | b'?' => end -= 1,
            b'\'' => {
                let count = single_quotes
                    .get_or_insert_with(|| bytes[..end].iter().filter(|&&b| b == b'\'').count());
                if *count % 2 == 1 {
                    *count -= 1;
                    end -= 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    end
}

fn has_valid_http_authority(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return false;
    }
    let hostport = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => {
            if userinfo.is_empty() || hostport.is_empty() {
                return false;
            }
            hostport
        }
        None => authority,
    };
    if let Some(after_open) = hostport.strip_prefix('[') {
        return is_valid_ipv6_hostport(after_open);
    }
    let (host, port) = match hostport.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (hostport, None),
    };
    if let Some(port) = port
        && !is_valid_port(port)
    {
        return false;
    }
    is_valid_host(host)
}

fn is_valid_ipv6_hostport(after_open: &str) -> bool {
    let Some((addr, after_close)) = after_open.split_once(']') else {
        return false;
    };
    if !is_valid_ipv6_literal(addr) {
        return false;
    }
    if after_close.is_empty() {
        return true;
    }
    after_close.strip_prefix(':').is_some_and(is_valid_port)
}

fn is_valid_ipv6_literal(addr: &str) -> bool {
    let (ip, zone) = match addr.split_once('%') {
        Some((ip, zone)) => (ip, Some(zone)),
        None => (addr, None),
    };
    if ip.parse::<Ipv6Addr>().is_err() {
        return false;
    }
    let Some(zone) = zone else {
        return true;
    };
    // Support RFC 6874 `%25<zone>` as well as raw `%<zone>` identifiers.
    let zone = zone.strip_prefix("25").unwrap_or(zone);
    !zone.is_empty()
        && zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

fn is_valid_host(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn logical_page_local_bounds(
    screen: &Screen,
    local: usize,
) -> Option<Range<usize>> {
    let page = screen.page_memory.as_ref()?;
    let first_start = *page.page_starts.first()?;
    if local < first_start {
        return Some(0..first_start);
    }
    let page_idx = page
        .page_starts
        .partition_point(|&start| start <= local)
        .checked_sub(1)?;
    let start = page.page_starts[page_idx];
    let next_start = page
        .page_starts
        .get(page_idx + 1)
        .copied()
        .unwrap_or(screen.grid.rows.len());
    let end = start
        .saturating_add(page.lines_per_page as usize)
        .min(next_start);
    if local >= end {
        return Some(local..local.saturating_add(1));
    }
    Some(start..end)
}

fn logical_page_doc_bounds(
    screen: &Screen,
    anchor_row: u64,
) -> Option<Range<u64>> {
    match crate::screen::resolve_document_row(screen, anchor_row)? {
        crate::screen::DocumentRowRef::Active { local, .. } => {
            let bounds = logical_page_local_bounds(screen, local)?;
            let start = anchor_row.saturating_sub((local - bounds.start) as u64);
            let end = anchor_row.saturating_add((bounds.end - local) as u64);
            Some(start..end)
        }
        _ => None,
    }
}

/// Return whether `document_row` continues a retained soft-wrapped predecessor
/// row in the same logical page. Evicted or cleared predecessors are not
/// tracked so plain-text URL detection stays stateless and best-effort.
pub(crate) fn row_wrapped_from_prev(
    screen: &Screen,
    document_row: u64,
) -> bool {
    let min_row = logical_page_doc_bounds(screen, document_row).map_or(0, |bounds| bounds.start);
    let Some(prev_id) = document_row.checked_sub(1) else {
        return false;
    };
    if prev_id < min_row {
        return false;
    }
    rendered_row_ref(screen, prev_id).is_some_and(|prev| prev.wrapped)
}

#[derive(Clone, Copy)]
struct LogicalCellSpan {
    row_id: u64,
    cols: (u32, u32),
    bytes: (usize, usize),
}

struct LogicalLine {
    text: String,
    cells: Vec<LogicalCellSpan>,
}

enum RowBarriers<'a> {
    Live(&'a [CellMeta]),
    Snapshot {
        attrs: &'a [CellAttrs],
        has_link: &'a [bool],
    },
}

struct ScanRow<'a> {
    row_id: u64,
    text: RowText<'a>,
    barriers: RowBarriers<'a>,
}

fn is_wide_anchor_at(
    cells: &[SmolStr],
    col: usize,
) -> bool {
    let Some(anchor) = cells.get(col) else {
        return false;
    };
    let Some(right) = cells.get(col + 1) else {
        return false;
    };
    let anchor = anchor.as_str();
    !anchor.is_empty() && anchor != " " && right.is_empty()
}

impl<'a> ScanRow<'a> {
    fn from_live(
        row_id: u64,
        row: &'a Row,
    ) -> Self {
        Self {
            row_id,
            text: row.text(),
            barriers: RowBarriers::Live(&row.meta),
        }
    }

    fn from_snapshot(
        row_id: u64,
        row: &'a RowSnapshot,
    ) -> Self {
        let text = match &row.selection_row {
            Some(captured) => captured.text_row(row),
            None => RowText {
                cells: &row.cells,
                spaces: RowSpaces::Captured(&[]),
                line_attr: row.line_attr,
                sized_text: &row.sized_text,
                wrapped: false,
                wrap_end: None,
            },
        };
        Self {
            row_id,
            text,
            barriers: RowBarriers::Snapshot {
                attrs: &row.attrs,
                has_link: &row.has_link,
            },
        }
    }

    fn is_barrier(
        &self,
        col: usize,
    ) -> bool {
        match self.barriers {
            RowBarriers::Live(meta) => meta
                .get(col)
                .is_some_and(|cell| cell.link.is_some() || cell.attrs.contains(CellAttrs::HIDDEN)),
            RowBarriers::Snapshot { attrs, has_link } => {
                has_link.get(col).copied().unwrap_or(false)
                    || attrs
                        .get(col)
                        .is_some_and(|attr| attr.contains(CellAttrs::HIDDEN))
            }
        }
    }

    fn effective_limit(
        &self,
        continues: bool,
    ) -> usize {
        let len = self.text.cells.len() as u32;
        let display_cols = self.text.line_attr.display_cols(len).min(len) as usize;
        if continues {
            self.text.wrapped_text_limit().min(display_cols)
        } else {
            display_cols
        }
    }

    fn logical_text_bytes(
        &self,
        continues: bool,
    ) -> usize {
        let limit = self.effective_limit(continues);
        let mut total = 0usize;
        let mut col = 0;
        while col < limit {
            if let Some(slice) = TextSlice::at(self.text.sized_text, col) {
                col = slice.columns().end.min(limit).max(col + 1);
                continue;
            }
            if self.is_barrier(col) {
                total += 1;
                col = if is_wide_anchor_at(self.text.cells, col) {
                    (col + 2).min(limit)
                } else {
                    col + 1
                };
                continue;
            }
            total += font41::drcs_cell_text(&self.text.cells[col]).len();
            col += 1;
        }
        total
    }
}

#[inline]
fn advance_scheme_prefilter(
    matched: &mut u8,
    bytes: &[u8],
) -> bool {
    for &b in bytes {
        if *matched == 0 {
            if b == b':' {
                *matched = 1;
            }
        } else if b == b'/' {
            *matched += 1;
            if *matched == 3 {
                return true;
            }
        } else {
            *matched = u8::from(b == b':');
        }
    }
    false
}

/// Return whether a lower OSC 66 slice (`row_offset > 0`) on `rows[idx]`
/// belongs to an earlier anchor row in this same wrapped logical line.
fn lower_slice_belongs_to_line(
    rows: &[ScanRow<'_>],
    idx: usize,
    row: &ScanRow<'_>,
    row_offset: u8,
    truncated_before: bool,
) -> bool {
    let Some(anchor_id) = row.row_id.checked_sub(u64::from(row_offset)) else {
        return false;
    };
    if let Some(prev_idx) = idx.checked_sub(usize::from(row_offset))
        && rows[prev_idx].row_id == anchor_id
    {
        return true;
    }
    truncated_before && anchor_id < rows[0].row_id
}

/// Zero-allocation prefilter for `://` across normal cells and wrapped rows so
/// lines without a scheme skip `LogicalLine` construction.
fn rows_may_contain_scheme(
    rows: &[ScanRow<'_>],
    truncated_before: bool,
    truncated_after: bool,
) -> bool {
    let mut matched = 0u8;
    for (idx, row) in rows.iter().enumerate() {
        let continues = idx + 1 < rows.len() || truncated_after;
        let limit = row.effective_limit(continues);
        let mut col = 0;
        while col < limit {
            if let Some(slice) = TextSlice::at(row.text.sized_text, col) {
                let end = slice.columns().end.min(limit);
                if slice.row_offset == 0
                    || !lower_slice_belongs_to_line(
                        rows,
                        idx,
                        row,
                        slice.row_offset,
                        truncated_before,
                    )
                {
                    matched = 0;
                }
                col = end.max(col + 1);
                continue;
            }
            let cell = &row.text.cells[col];
            let bytes = cell.as_bytes();
            let checked = if bytes.len() <= 1 {
                bytes
            } else {
                font41::drcs_cell_text(cell).as_bytes()
            };
            if advance_scheme_prefilter(&mut matched, checked) {
                return true;
            }
            col += 1;
        }
    }
    false
}

fn assemble_logical_line(
    rows: &[ScanRow<'_>],
    truncated_before: bool,
    truncated_after: bool,
) -> Option<LogicalLine> {
    if !rows_may_contain_scheme(rows, truncated_before, truncated_after) {
        return None;
    }

    let mut text = String::new();
    let mut cells = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let continues = idx + 1 < rows.len() || truncated_after;
        let limit = row.effective_limit(continues);
        let mut col = 0;
        while col < limit {
            // Plain-text URL detection skips OSC 66 scaled text (explicit OSC 8
            // links on OSC 66 cells still work via the hyperlink path). Lower
            // slices belonging to an earlier row of this wrapped line are
            // skipped transparently so normal wrapped URLs alongside an OSC 66
            // glyph still resolve.
            if let Some(slice) = TextSlice::at(row.text.sized_text, col) {
                let end = slice.columns().end.min(limit);
                if slice.row_offset == 0
                    || !lower_slice_belongs_to_line(
                        rows,
                        idx,
                        row,
                        slice.row_offset,
                        truncated_before,
                    )
                {
                    if (col..end).any(|c| row.is_barrier(c)) {
                        text.push('\0');
                    } else {
                        text.push(' ');
                    }
                }
                col = end.max(col + 1);
                continue;
            }
            if row.is_barrier(col) {
                let end = if is_wide_anchor_at(row.text.cells, col) {
                    (col + 2).min(limit)
                } else {
                    col + 1
                };
                push_barrier(row, col, &mut text);
                col = end;
                continue;
            }
            let cell = &row.text.cells[col];
            if cell.is_empty() {
                col += 1;
                continue;
            }
            let end = if is_wide_anchor_at(row.text.cells, col) {
                (col + 2).min(limit)
            } else {
                col + 1
            };
            append_cell_span(row, col, end, &mut text, &mut cells);
            col = end;
        }
    }

    Some(LogicalLine { text, cells })
}

fn push_barrier(
    row: &ScanRow<'_>,
    col: usize,
    text: &mut String,
) {
    let piece = font41::drcs_cell_text(&row.text.cells[col]);
    if piece.chars().any(is_token_char) {
        text.push('\0');
    } else {
        text.push(' ');
    }
}

fn append_cell_span(
    row: &ScanRow<'_>,
    col: usize,
    end: usize,
    text: &mut String,
    cells: &mut Vec<LogicalCellSpan>,
) {
    let piece = font41::drcs_cell_text(&row.text.cells[col]);
    if piece.is_empty() {
        return;
    }
    let start_byte = text.len();
    text.push_str(piece);
    let end_byte = text.len();
    cells.push(LogicalCellSpan {
        row_id: row.row_id,
        cols: (col as u32, end as u32),
        bytes: (start_byte, end_byte),
    });
}

struct MatchedUrl {
    url: String,
    row_spans: Vec<(u64, u32, u32)>,
}

fn match_url_at_point(
    rows: &[ScanRow<'_>],
    truncated_before: bool,
    truncated_after: bool,
    target_row: u64,
    target_col: u32,
) -> Option<MatchedUrl> {
    let line = assemble_logical_line(rows, truncated_before, truncated_after)?;
    let target_cell = line.cells.iter().find(|cell| {
        cell.row_id == target_row && target_col >= cell.cols.0 && target_col < cell.cols.1
    })?;
    let urls = find_urls_in_text_bounded(&line.text, truncated_before, truncated_after);
    let mut cell_idx = 0usize;
    for span in urls {
        while cell_idx < line.cells.len() && line.cells[cell_idx].bytes.1 <= span.start {
            cell_idx += 1;
        }
        if target_cell.bytes.0 < span.end && target_cell.bytes.1 > span.start {
            let mut row_spans: Vec<(u64, u32, u32)> = Vec::new();
            let mut cursor = cell_idx;
            while cursor < line.cells.len() && line.cells[cursor].bytes.0 < span.end {
                let cell = line.cells[cursor];
                match row_spans.last_mut() {
                    Some((row_id, _, end_col))
                        if *row_id == cell.row_id && *end_col == cell.cols.0 =>
                    {
                        *end_col = cell.cols.1;
                    }
                    _ => row_spans.push((cell.row_id, cell.cols.0, cell.cols.1)),
                }
                cursor += 1;
            }
            return Some(MatchedUrl {
                url: line.text[span].to_owned(),
                row_spans,
            });
        }
    }
    None
}

struct CollectedRows<'a> {
    rows: Vec<ScanRow<'a>>,
    scan_capped_before: bool,
    scan_capped_after: bool,
}

fn collect_live_logical_rows<'a>(
    screen: &'a Screen,
    anchor_row: u64,
) -> Option<CollectedRows<'a>> {
    let center = rendered_row_ref(screen, anchor_row)?;
    let page_bounds = logical_page_doc_bounds(screen, anchor_row);
    let min_row = page_bounds.as_ref().map_or(0, |bounds| bounds.start);
    let max_row_excl = page_bounds.as_ref().map_or(u64::MAX, |bounds| bounds.end);

    let mut before = Vec::new();
    let mut bytes_before = 0usize;
    let mut steps_before = 0usize;
    let mut scan_capped_before = false;
    let mut cursor = anchor_row;
    while cursor > min_row {
        let prev_id = cursor - 1;
        let Some(prev) = rendered_row_ref(screen, prev_id) else {
            break;
        };
        if !prev.wrapped {
            break;
        }
        if bytes_before > MAX_URI_BYTES || steps_before >= MAX_WRAPPED_SCAN_ROWS {
            scan_capped_before = true;
            break;
        }
        let scan = ScanRow::from_live(prev_id, prev);
        bytes_before = bytes_before.saturating_add(scan.logical_text_bytes(true));
        steps_before += 1;
        before.push(scan);
        cursor = prev_id;
    }
    before.reverse();

    let mut rows = before;
    rows.push(ScanRow::from_live(anchor_row, center));

    let mut scan_capped_after = false;
    if center.wrapped {
        let mut bytes_after = 0usize;
        let mut steps_after = 0usize;
        let mut cursor = anchor_row;
        while let Some(next_id) = cursor.checked_add(1) {
            if next_id >= max_row_excl {
                break;
            }
            let Some(next) = rendered_row_ref(screen, next_id) else {
                break;
            };
            if bytes_after > MAX_URI_BYTES || steps_after >= MAX_WRAPPED_SCAN_ROWS {
                scan_capped_after = true;
                break;
            }
            let scan = ScanRow::from_live(next_id, next);
            bytes_after = bytes_after.saturating_add(scan.logical_text_bytes(next.wrapped));
            steps_after += 1;
            rows.push(scan);
            cursor = next_id;
            if !next.wrapped {
                break;
            }
        }
    }

    Some(CollectedRows {
        rows,
        scan_capped_before,
        scan_capped_after,
    })
}

fn snapshot_row_key(
    row: &RowSnapshot,
    using_document_ids: bool,
) -> Option<u64> {
    if using_document_ids {
        row.selection_row.as_ref().map(|cap| cap.row_id())
    } else {
        Some(u64::from(row.screen_row))
    }
}

fn collect_snapshot_logical_rows<'a>(
    snapshot: &'a TermSnapshot,
    anchor_idx: usize,
    using_document_ids: bool,
) -> CollectedRows<'a> {
    let anchor = &snapshot.rows[anchor_idx];
    let anchor_id = snapshot_row_key(anchor, using_document_ids)
        .unwrap_or_else(|| u64::from(anchor.screen_row));
    let standalone = anchor.sticky_prompt
        || snapshot.status_line_row == Some(anchor.screen_row)
        || anchor.selection_row.is_none();
    if standalone {
        let scan_capped_before = anchor.wrapped_from_prev;
        let scan_capped_after = anchor
            .selection_row
            .as_ref()
            .is_some_and(|cap| cap.is_wrapped());
        return CollectedRows {
            rows: vec![ScanRow::from_snapshot(anchor_id, anchor)],
            scan_capped_before,
            scan_capped_after,
        };
    }

    let mut before = Vec::new();
    let mut bytes_before = 0usize;
    let mut steps_before = 0usize;
    let mut scan_capped_before = false;
    let mut cur_idx = anchor_idx;
    while cur_idx > 0 {
        let prev_idx = cur_idx - 1;
        let prev = &snapshot.rows[prev_idx];
        let cur = &snapshot.rows[cur_idx];
        let (Some(prev_cap), Some(cur_cap)) = (&prev.selection_row, &cur.selection_row) else {
            break;
        };
        if prev.block_separator
            || prev.sticky_prompt
            || snapshot.status_line_row == Some(prev.screen_row)
            || prev.screen_row.checked_add(1) != Some(cur.screen_row)
            || prev_cap.row_id().checked_add(1) != Some(cur_cap.row_id())
        {
            if cur.wrapped_from_prev {
                scan_capped_before = true;
            }
            break;
        }
        if !prev_cap.is_wrapped() {
            break;
        }
        if bytes_before > MAX_URI_BYTES || steps_before >= MAX_WRAPPED_SCAN_ROWS {
            scan_capped_before = true;
            break;
        }
        let prev_key = snapshot_row_key(prev, using_document_ids)
            .unwrap_or_else(|| u64::from(prev.screen_row));
        let scan = ScanRow::from_snapshot(prev_key, prev);
        bytes_before = bytes_before.saturating_add(scan.logical_text_bytes(true));
        steps_before += 1;
        before.push(scan);
        cur_idx = prev_idx;
    }
    if cur_idx == 0 && snapshot.rows[0].wrapped_from_prev {
        scan_capped_before = true;
    }
    before.reverse();

    let mut rows = before;
    rows.push(ScanRow::from_snapshot(anchor_id, anchor));

    let mut scan_capped_after = false;
    let mut bytes_after = 0usize;
    let mut steps_after = 0usize;
    let mut cur_idx = anchor_idx;
    while snapshot.rows[cur_idx]
        .selection_row
        .as_ref()
        .is_some_and(|cap| cap.is_wrapped())
    {
        let next_idx = cur_idx + 1;
        let Some(next) = snapshot.rows.get(next_idx) else {
            scan_capped_after = true;
            break;
        };
        let cur = &snapshot.rows[cur_idx];
        let (Some(cur_cap), Some(next_cap)) = (&cur.selection_row, &next.selection_row) else {
            scan_capped_after = true;
            break;
        };
        if next.block_separator
            || next.sticky_prompt
            || snapshot.status_line_row == Some(next.screen_row)
            || cur.screen_row.checked_add(1) != Some(next.screen_row)
            || cur_cap.row_id().checked_add(1) != Some(next_cap.row_id())
        {
            scan_capped_after = true;
            break;
        }
        if bytes_after > MAX_URI_BYTES || steps_after >= MAX_WRAPPED_SCAN_ROWS {
            scan_capped_after = true;
            break;
        }
        let next_key = snapshot_row_key(next, using_document_ids)
            .unwrap_or_else(|| u64::from(next.screen_row));
        let scan = ScanRow::from_snapshot(next_key, next);
        bytes_after = bytes_after.saturating_add(scan.logical_text_bytes(next_cap.is_wrapped()));
        steps_after += 1;
        rows.push(scan);
        cur_idx = next_idx;
    }

    CollectedRows {
        rows,
        scan_capped_before,
        scan_capped_after,
    }
}

fn push_hovered_span(
    out: &mut Vec<HoveredUrlRow>,
    screen_row: u32,
    start_col: u32,
    end_col: u32,
) {
    if start_col >= end_col {
        return;
    }
    out.push(HoveredUrlRow {
        screen_row,
        start_col,
        end_col,
    });
}

fn normalize_hovered_rows(rows: &mut Vec<HoveredUrlRow>) {
    rows.sort_unstable_by_key(|span| (span.screen_row, span.start_col, span.end_col));
    let mut write = 0usize;
    for read in 0..rows.len() {
        let next = rows[read].clone();
        if write > 0 {
            let prev = &mut rows[write - 1];
            if prev.screen_row == next.screen_row && next.start_col <= prev.end_col {
                prev.end_col = prev.end_col.max(next.end_col);
                continue;
            }
        }
        rows[write] = next;
        write += 1;
    }
    rows.truncate(write);
}

fn project_matched_url_to_snapshot(
    snapshot: &TermSnapshot,
    matched: MatchedUrl,
    using_document_ids: bool,
) -> HoveredUrl {
    let mut rows = Vec::new();
    for snap_row in &snapshot.rows {
        if snap_row.block_separator || snapshot.status_line_row == Some(snap_row.screen_row) {
            continue;
        }
        let Some(row_key) = snapshot_row_key(snap_row, using_document_ids) else {
            continue;
        };
        let row_len = snap_row.cells.len() as u32;
        for &(id, start_col, end_col) in &matched.row_spans {
            if id == row_key {
                push_hovered_span(
                    &mut rows,
                    snap_row.screen_row,
                    start_col.min(row_len),
                    end_col.min(row_len),
                );
            }
        }
    }
    normalize_hovered_rows(&mut rows);
    HoveredUrl {
        url: matched.url,
        rows,
    }
}

/// Project hover underlines from a DEC double-height top row (`ESC #3`) onto
/// its paired bottom row (`ESC #4`) when both rows represent the same URL,
/// because the renderer paints underlines on the bottom half of double-height
/// glyphs.
fn project_double_height_bottom_spans(
    snapshot: &TermSnapshot,
    live_terminal: Option<&Terminal>,
    hovered: &mut HoveredUrl,
) {
    let mut extra = Vec::new();
    for span in &hovered.rows {
        let Some(top) = snapshot
            .rows
            .iter()
            .find(|row| row.screen_row == span.screen_row)
        else {
            continue;
        };
        if top.line_attr != LineAttr::DoubleHeightTop || top.sticky_prompt {
            continue;
        }
        let Some(bottom_screen_row) = span.screen_row.checked_add(1) else {
            continue;
        };
        if hovered
            .rows
            .iter()
            .any(|existing| existing.screen_row == bottom_screen_row)
        {
            continue;
        }
        let Some(bottom) = snapshot
            .rows
            .iter()
            .find(|row| row.screen_row == bottom_screen_row)
        else {
            continue;
        };
        if bottom.line_attr != LineAttr::DoubleHeightBottom
            || bottom.block_separator
            || bottom.sticky_prompt
            || snapshot.status_line_row == Some(bottom.screen_row)
        {
            continue;
        }
        if let Some(top_cap) = &top.selection_row
            && bottom
                .selection_row
                .as_ref()
                .is_none_or(|bottom_cap| bottom_cap.row_id() != top_cap.row_id() + 1)
        {
            continue;
        }
        let Some(physical_col) = span.start_col.checked_mul(2) else {
            continue;
        };
        // Use the non-projecting inner lookup so a wrapped double-height URL
        // can never recurse back into `project_double_height_bottom_spans`.
        if let Some(bottom_hovered) = plain_text_url_at_snapshot_inner(
            snapshot,
            live_terminal,
            bottom.screen_row,
            physical_col,
        ) && bottom_hovered.url == hovered.url
        {
            extra.extend(bottom_hovered.rows);
        }
    }
    if !extra.is_empty() {
        hovered.rows.extend(extra);
        normalize_hovered_rows(&mut hovered.rows);
    }
}

/// Detect the plain-text URL covering `(document_row, logical_col)` in
/// `screen`.
pub(crate) fn plain_text_url_at_document_row(
    screen: &Screen,
    document_row: u64,
    logical_col: u32,
) -> Option<String> {
    let row = rendered_row_ref(screen, document_row)?;
    if TextSlice::at(&row.sized_text, logical_col as usize).is_some() {
        return None;
    }
    let collected = collect_live_logical_rows(screen, document_row)?;
    match_url_at_point(
        &collected.rows,
        collected.scan_capped_before,
        collected.scan_capped_after,
        document_row,
        logical_col,
    )
    .map(|matched| matched.url)
}

/// Detect the plain-text URL covering a cell in a single standalone row.
pub(crate) fn plain_text_url_in_row(
    row: &Row,
    screen_col: u32,
    output_screen_row: u32,
) -> Option<HoveredUrl> {
    let (_, logical_col) = row.text_hit(screen_col);
    if TextSlice::at(&row.sized_text, logical_col as usize).is_some()
        || row
            .meta
            .get(logical_col as usize)
            .is_some_and(|cell| cell.link.is_some() || cell.attrs.contains(CellAttrs::HIDDEN))
    {
        return None;
    }
    let rows = [ScanRow::from_live(0, row)];
    let matched = match_url_at_point(&rows, false, false, 0, logical_col)?;
    let mut out = Vec::new();
    for (_, start_col, end_col) in matched.row_spans {
        push_hovered_span(&mut out, output_screen_row, start_col, end_col);
    }
    normalize_hovered_rows(&mut out);
    Some(HoveredUrl {
        url: matched.url,
        rows: out,
    })
}

/// Resolve a plain-text URL and its visible row spans at
/// `(screen_row, physical_col)` in a presented `TermSnapshot`.
pub fn plain_text_url_at_snapshot(
    snapshot: &TermSnapshot,
    screen_row: u32,
    physical_col: u32,
) -> Option<HoveredUrl> {
    plain_text_url_at_snapshot_with_terminal(snapshot, None, screen_row, physical_col)
}

/// Resolve a plain-text URL and its visible row spans at
/// `(screen_row, physical_col)` in `snapshot`. When `live_terminal` is
/// provided and still matches `snapshot`'s generation and viewport, wrapped
/// lines extending above or below the viewport are scanned in full from the
/// live screen; otherwise this falls back to snapshot-only lookup.
pub fn plain_text_url_at_snapshot_with_terminal(
    snapshot: &TermSnapshot,
    live_terminal: Option<&Terminal>,
    screen_row: u32,
    physical_col: u32,
) -> Option<HoveredUrl> {
    let mut hovered =
        plain_text_url_at_snapshot_inner(snapshot, live_terminal, screen_row, physical_col)?;
    project_double_height_bottom_spans(snapshot, live_terminal, &mut hovered);
    Some(hovered)
}

fn plain_text_url_at_snapshot_inner(
    snapshot: &TermSnapshot,
    live_terminal: Option<&Terminal>,
    screen_row: u32,
    physical_col: u32,
) -> Option<HoveredUrl> {
    if physical_col >= snapshot.viewport_cols || snapshot.status_line_row == Some(screen_row) {
        return None;
    }
    let clicked_idx = snapshot
        .rows
        .iter()
        .position(|row| row.screen_row == screen_row)?;
    let clicked = &snapshot.rows[clicked_idx];
    if clicked.block_separator {
        return None;
    }
    let logical_col =
        physical_col / u32::from(clicked.line_attr.text_layout().0.columns_per_cell());
    if logical_col as usize >= clicked.cells.len()
        || TextSlice::at(&clicked.sized_text, logical_col as usize).is_some()
    {
        return None;
    }

    // Prefer scanning the live logical line when `live_terminal` still matches
    // `snapshot` so offscreen wrapped continuations resolve in full without
    // reading mutated live cells for a stale snapshot.
    if let Some(terminal) = live_terminal
        && terminal.matches_render_snapshot(snapshot)
        && let Some(captured) = &clicked.selection_row
        && let Some(clicked_live) = rendered_row_ref(terminal.active(), captured.row_id())
        && captured.matches_live_row(clicked, clicked_live)
    {
        let screen = terminal.active();
        let anchor_doc_row = captured.row_id();
        let anchor_col = clicked_live.text().grapheme_start(logical_col as usize) as u32;
        if clicked_live
            .meta
            .get(anchor_col as usize)
            .is_some_and(|cell| cell.link.is_some() || cell.attrs.contains(CellAttrs::HIDDEN))
        {
            return None;
        }
        let collected = collect_live_logical_rows(screen, anchor_doc_row)?;
        let matched = match_url_at_point(
            &collected.rows,
            collected.scan_capped_before,
            collected.scan_capped_after,
            anchor_doc_row,
            anchor_col,
        )?;
        return Some(project_matched_url_to_snapshot(snapshot, matched, true));
    }

    let anchor_col =
        if logical_col > 0 && is_wide_anchor_at(&clicked.cells, logical_col as usize - 1) {
            logical_col - 1
        } else {
            logical_col
        };
    if clicked
        .has_link
        .get(anchor_col as usize)
        .copied()
        .unwrap_or(false)
        || clicked
            .attrs
            .get(anchor_col as usize)
            .is_some_and(|attr| attr.contains(CellAttrs::HIDDEN))
    {
        return None;
    }

    let using_document_ids = clicked.selection_row.is_some();
    let collected = collect_snapshot_logical_rows(snapshot, clicked_idx, using_document_ids);
    let anchor_key = snapshot_row_key(clicked, using_document_ids)
        .unwrap_or_else(|| u64::from(clicked.screen_row));
    let matched = match_url_at_point(
        &collected.rows,
        collected.scan_capped_before,
        collected.scan_capped_after,
        anchor_key,
        anchor_col,
    )?;
    Some(project_matched_url_to_snapshot(
        snapshot,
        matched,
        using_document_ids,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<&str> {
        find_urls_in_text(text)
            .into_iter()
            .map(|range| &text[range])
            .collect()
    }

    #[test]
    fn detects_basic_http_and_https_urls() {
        assert_eq!(
            found("visit https://example.com/path?a=1&b=2#frag now"),
            vec!["https://example.com/path?a=1&b=2#frag"]
        );
        assert_eq!(
            found("HTTP://LOCALHOST:8080/status and https://127.0.0.1/"),
            vec!["HTTP://LOCALHOST:8080/status", "https://127.0.0.1/"]
        );
    }

    #[test]
    fn trims_trailing_punctuation_and_preserves_explicit_and_balanced_delimiters() {
        assert_eq!(
            found("(https://en.wikipedia.org/wiki/Rust_(programming_language))."),
            vec!["https://en.wikipedia.org/wiki/Rust_(programming_language)"]
        );
        assert_eq!(
            found("see https://example.com/a[1], https://example.com/b;"),
            vec!["https://example.com/a[1]", "https://example.com/b"]
        );
        assert_eq!(
            found("<https://example.com/angle> 'https://example.com/quote'"),
            vec!["https://example.com/angle", "https://example.com/quote"]
        );
        // Matched surrounding delimiters establish explicit URL boundaries so
        // valid trailing URL punctuation and parens are preserved, while
        // unquoted prose still trims sentence punctuation.
        assert_eq!(
            found("curl 'https://example.org/files/urgent!'"),
            vec!["https://example.org/files/urgent!"]
        );
        assert_eq!(
            found("curl \"https://demo)user@example.org/files\""),
            vec!["https://demo)user@example.org/files"]
        );
        assert_eq!(
            found("<https://example.org/files/urgent!> `https://example.org/q?`"),
            vec![
                "https://example.org/files/urgent!",
                "https://example.org/q?"
            ]
        );
        assert_eq!(
            found("[alert](https://example.org/files/urgent!)"),
            vec!["https://example.org/files/urgent!"]
        );
        assert_eq!(
            found("visit https://example.org/files/urgent!"),
            vec!["https://example.org/files/urgent"]
        );
        // Balanced single quotes inside unquoted URLs are preserved, while
        // single-quoted URLs stop at their closing single quote so adjacent
        // quoted items remain separate.
        assert_eq!(
            found("https://api.example/items?name='Bob'"),
            vec!["https://api.example/items?name='Bob'"]
        );
        assert_eq!(
            found("['https://one.test/a','https://two.test/b']"),
            vec!["https://one.test/a", "https://two.test/b"]
        );
        // Unmatched closing delimiters split Markdown links while preserving
        // balanced brackets and parentheses inside each URL.
        assert_eq!(
            found("[https://example.com/path](https://other.test)"),
            vec!["https://example.com/path", "https://other.test"]
        );
        assert_eq!(
            found("[[https://[::1]:8080/a[0]]](https://en.wikipedia.org/wiki/Rust_(lang))"),
            vec![
                "https://[::1]:8080/a[0]",
                "https://en.wikipedia.org/wiki/Rust_(lang)"
            ]
        );
        // An unmatched `)` or apostrophe inside userinfo does not truncate
        // into a different host.
        assert!(found("https://dev.local:12)34@prod.test/path").is_empty());
        assert!(found("'https://dev.test:12'34@prod.test/path'").is_empty());
        assert!(find_urls_in_text_bounded("https://dev.local:12)", false, true).is_empty());
        assert_eq!(
            found("(https://dev.local:12) and user@prod.test"),
            vec!["https://dev.local:12"]
        );
    }

    #[test]
    fn supports_ipv6_userinfo_and_rejects_non_ascii_spoofing() {
        assert_eq!(
            found("https://[::1]:8443/api and http://[fe80::1%25eth0]/"),
            vec!["https://[::1]:8443/api", "http://[fe80::1%25eth0]/"]
        );
        assert_eq!(
            found("https://user:pass@example.com/path"),
            vec!["https://user:pass@example.com/path"]
        );
        // Non-ASCII characters anywhere in the token reject the whole token,
        // including Unicode domain-label separators.
        assert!(found("https://ex\u{0430}mple.com").is_empty());
        assert!(found("https://example.com/caf\u{00e9}").is_empty());
        assert!(found("https://one.test/caf\u{00e9}?next=https://two.test").is_empty());
        assert!(found("https://docs.example\u{3002}org/topic").is_empty());
        assert!(found("https://docs.example\u{FF0E}org").is_empty());
        assert!(found("https://docs.example\u{FF61}org").is_empty());
    }

    #[test]
    fn stops_at_terminal_borders_and_unicode_quotes() {
        assert_eq!(
            found("\u{2502}https://example.com/box\u{2502}"),
            vec!["https://example.com/box"]
        );
        assert_eq!(
            found("\u{300c}https://example.com/cjk\u{300d}"),
            vec!["https://example.com/cjk"]
        );
        assert_eq!(
            found("\u{e0b0}https://example.com/icon\u{e0b2}"),
            vec!["https://example.com/icon"]
        );
        assert_eq!(
            found("\u{201c}https://example.com/quoted\u{201d}"),
            vec!["https://example.com/quoted"]
        );
    }

    #[test]
    fn rejects_invalid_schemes_boundaries_and_authorities() {
        assert!(found("ftp://example.com/file").is_empty());
        assert!(found("www.example.com").is_empty());
        assert!(found("myhttps://example.com").is_empty());
        assert!(found("https://").is_empty());
        assert!(found("https://-bad.example").is_empty());
        assert!(found("https://example.com:99999").is_empty());
        assert!(found("https://@example.com").is_empty());
    }

    #[test]
    fn rejects_urls_exceeding_max_uri_bytes() {
        let exact = format!(
            "https://a/{}",
            "x".repeat(MAX_URI_BYTES - "https://a/".len())
        );
        assert_eq!(exact.len(), MAX_URI_BYTES);
        assert_eq!(found(&exact), vec![exact.as_str()]);
        assert_eq!(found(&format!("({exact})")), vec![exact.as_str()]);

        let too_long = format!("{exact}y");
        assert!(found(&too_long).is_empty());
        assert!(found(&format!("{too_long}?to=https://inner.test")).is_empty());
        assert_eq!(
            found(&format!("[{too_long}](https://inner.test)")),
            vec!["https://inner.test"]
        );

        let repeated = format!("{} https://ok.test", "https://".repeat(400));
        assert_eq!(found(&repeated), vec!["https://ok.test"]);
    }

    #[test]
    fn snapshot_and_live_lookup_resolve_single_and_wrapped_urls() {
        let mut term = crate::test_support::TestTerm::new(20, 6, 100, 16, 8);
        let url = "https://example.com/wrapped/path";
        term.process(format!("\x1b[?1049hSee {url} end").as_bytes());
        let snap = crate::snapshot_terminal(&mut term.inner);

        // Plain-text URLs do not populate `RowSnapshot.has_link` eagerly.
        assert!(snap.rows.iter().all(|row| row.has_link.iter().all(|&v| !v)));

        let hovered = plain_text_url_at_snapshot(&snap, 0, 5).expect("url on row 0");
        assert_eq!(hovered.url, url);
        assert_eq!(
            hovered.rows,
            vec![
                HoveredUrlRow {
                    screen_row: 0,
                    start_col: 4,
                    end_col: 20,
                },
                HoveredUrlRow {
                    screen_row: 1,
                    start_col: 0,
                    end_col: 16,
                },
            ]
        );
        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 10), Some(hovered));
        assert_eq!(plain_text_url_at_snapshot(&snap, 0, 0), None);
        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 16), None);
    }

    #[test]
    fn live_screen_resolves_url_whose_continuation_scrolled_offscreen() {
        let mut term = crate::test_support::TestTerm::new(20, 2, 100, 16, 8);
        let url = "https://example.com/long/wrapped/path";
        term.process(format!("top\r\n{url}\r\nbottom").as_bytes());
        term.inner.scroll_viewport_up(2);
        let snap = crate::snapshot_terminal(&mut term.inner);

        // Snapshot-only lookup rejects the truncated URL at the bottom cut.
        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 2), None);
        // Live terminal lookup resolves the full offscreen wrapped URL and
        // projects only the visible row span.
        let hovered = plain_text_url_at_snapshot_with_terminal(&snap, Some(&term.inner), 1, 2)
            .expect("offscreen wrapped URL");
        assert_eq!(hovered.url, url);
        assert_eq!(
            hovered.rows,
            vec![HoveredUrlRow {
                screen_row: 1,
                start_col: 0,
                end_col: 20,
            }]
        );

        // Once the live terminal mutates, snapshot lookup falls back to the
        // snapshot instead of mixing mutated live rows into it.
        let mut stale = crate::test_support::TestTerm::new(20, 3, 100, 16, 8);
        stale.process(b"\x1b[?1049hhttps://example.test/before");
        let before_snap = crate::snapshot_terminal(&mut stale.inner);
        stale.process(b"\x1b[2;1H/after ");
        assert_eq!(
            plain_text_url_at_snapshot_with_terminal(&before_snap, Some(&stale.inner), 0, 4)
                .map(|h| h.url)
                .as_deref(),
            Some("https://example.test/before")
        );
    }

    #[test]
    fn osc8_and_hidden_barriers_take_precedence_and_block_embedded_schemes() {
        let mut term = crate::test_support::TestTerm::new(60, 3, 100, 16, 8);
        term.process(
            b"\x1b[?1049h\x1b]8;;https://osc.test\x1b\\https://plain.test\x1b]8;;\x1b\\\r\n\
              https://one.test/\x1b[8mx\x1b[28m?next=https://two.test",
        );
        let snap = crate::snapshot_terminal(&mut term.inner);

        assert!(snap.rows[0].has_link[0]);
        assert_eq!(plain_text_url_at_snapshot(&snap, 0, 0), None);
        assert_eq!(
            plain_text_url_at_snapshot_with_terminal(&snap, Some(&term.inner), 0, 0),
            None
        );

        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 0), None);
        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 24), None);

        // OSC 8 links inside Markdown labels or separate single-quoted items
        // do not poison an independent plain-text URL next to them.
        for line in [
            "[\x1b]8;;https://osc.test\x1b\\label\x1b]8;;\x1b\\](https://two.test/b)",
            "['\x1b]8;;https://one.test/a\x07https://one.test/a\x1b]8;;\x07','https://two.test/b']",
        ] {
            let mut sep = crate::test_support::TestTerm::new(80, 2, 100, 16, 8);
            sep.process(format!("\x1b[?1049h{line}").as_bytes());
            let sep_snap = crate::snapshot_terminal(&mut sep.inner);
            let col = sep_snap.rows[0]
                .cells
                .concat()
                .find("two")
                .expect("second url visible") as u32;
            assert_eq!(
                plain_text_url_at_snapshot(&sep_snap, 0, col)
                    .map(|h| h.url)
                    .as_deref(),
                Some("https://two.test/b")
            );
        }

        // Hidden text inside nested delimiters of an outer URL still blocks
        // embedded schemes after the closing delimiter.
        let mut nested = crate::test_support::TestTerm::new(60, 2, 100, 16, 8);
        nested.process(b"\x1b[?1049hhttps://one.test/((\x1b[8mX\x1b[28m))?next=https://two.test");
        let nested_snap = crate::snapshot_terminal(&mut nested.inner);
        let two_col = nested_snap.rows[0]
            .cells
            .concat()
            .find("two")
            .expect("second url visible") as u32;
        assert_eq!(plain_text_url_at_snapshot(&nested_snap, 0, 4), None);
        assert_eq!(plain_text_url_at_snapshot(&nested_snap, 0, two_col), None);
    }

    #[test]
    fn wrapped_url_scans_stop_at_vt420_page_boundaries() {
        let mut term = crate::test_support::TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b[1U\x1b[1V\x1b[4;1Hhttps://page1.exampl");
        term.inner.pane.active.grid.rows[3].wrapped = true;
        term.process(b"\x1b[1U/page2");
        term.process(b"\x1b[1V");
        let snap = crate::snapshot_terminal(&mut term.inner);

        let hovered = plain_text_url_at_snapshot_with_terminal(&snap, Some(&term.inner), 3, 2)
            .expect("page 1 url");
        assert_eq!(hovered.url, "https://page1.exampl");
    }

    #[test]
    fn double_width_double_height_and_status_line_rows_are_handled() {
        let mut term = crate::test_support::TestTerm::new(40, 4, 100, 16, 8);
        term.process(
            b"\x1b[?1049h\x1b#6https://wide.test\x1b[2$~\x1b[1$}\x1b[Hhttps://status.test\x1b[0$}",
        );
        let snap = crate::snapshot_terminal(&mut term.inner);

        let hovered = plain_text_url_at_snapshot(&snap, 0, 10).expect("double-width url");
        assert_eq!(hovered.url, "https://wide.test");
        assert_eq!(
            hovered.rows,
            vec![HoveredUrlRow {
                screen_row: 0,
                start_col: 0,
                end_col: 17,
            }]
        );

        let mut dh = crate::test_support::TestTerm::new(50, 4, 100, 16, 8);
        dh.process(b"\x1b[?1049h\x1b#3https://example.org\r\n\x1b#4https://example.org");
        let dh_snap = crate::snapshot_terminal(&mut dh.inner);
        let top_hover = plain_text_url_at_snapshot_with_terminal(&dh_snap, Some(&dh.inner), 0, 6)
            .expect("double-height top url");
        assert_eq!(top_hover.url, "https://example.org");
        assert_eq!(
            top_hover.rows,
            vec![
                HoveredUrlRow {
                    screen_row: 0,
                    start_col: 0,
                    end_col: 19,
                },
                HoveredUrlRow {
                    screen_row: 1,
                    start_col: 0,
                    end_col: 19,
                },
            ]
        );

        // Status line rows are not clickable plain-text links.
        let status_row = snap.status_line_row.expect("status line present");
        assert_eq!(plain_text_url_at_snapshot(&snap, status_row, 2), None);
    }

    #[test]
    fn osc66_cells_skip_auto_detection_without_breaking_adjacent_wrapped_urls() {
        // Plain-text URLs rendered via OSC 66 are skipped by auto-detection.
        let mut scaled = crate::test_support::TestTerm::new(40, 4, 100, 16, 8);
        scaled.process(b"\x1b[?1049h\x1b]66;s=2;https://scaled.test\x07");
        let scaled_snap = crate::snapshot_terminal(&mut scaled.inner);
        assert_eq!(plain_text_url_at_snapshot(&scaled_snap, 0, 2), None);
        assert_eq!(
            plain_text_url_at_snapshot_with_terminal(&scaled_snap, Some(&scaled.inner), 0, 2),
            None
        );

        // Normal wrapped URLs next to an OSC 8-linked scale-2 glyph still
        // resolve without the lower slice splitting the URL.
        let mut mixed = crate::test_support::TestTerm::new(20, 4, 100, 16, 8);
        mixed.process(
            b"\x1b[?1049h\x1b]8;;https://x.test\x07\x1b]66;s=2;X\x07\x1b]8;;\x07 https://example.com/foo/bar",
        );
        let mixed_snap = crate::snapshot_terminal(&mut mixed.inner);
        assert_eq!(
            plain_text_url_at_snapshot(&mixed_snap, 0, 5)
                .map(|h| h.url)
                .as_deref(),
            Some("https://example.com/foo/bar")
        );
    }

    #[test]
    fn snapshot_only_lookup_rejects_partial_urls_at_viewport_wrap_boundaries() {
        let mut term = crate::test_support::TestTerm::new(20, 2, 100, 16, 8);
        term.process(b"top\r\nhttps://example.test.org/paged");
        term.inner.scroll_viewport_up(1);
        let snap = crate::snapshot_terminal(&mut term.inner);
        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 4), None);

        let mut top = crate::test_support::TestTerm::new(20, 2, 100, 16, 8);
        top.process(b"https://outer.test/?u=https://inner.test/");
        let top_snap = crate::snapshot_terminal(&mut top.inner);
        assert!(
            top_snap.rows[0]
                .cells
                .concat()
                .contains("https://inner.test")
        );
        assert_eq!(plain_text_url_at_snapshot(&top_snap, 0, 5), None);

        // Clearing the screen after a wrapped row scrolled off does not
        // suppress fresh URLs printed at row 0, col 0.
        let mut cleared = crate::test_support::TestTerm::new(20, 2, 100, 16, 8);
        cleared.process(b"\x1b[?1049h12345678901234567890more\r\nlast");
        cleared.process(b"\x1b[2J\x1b[Hhttps://fresh.test");
        let cleared_snap = crate::snapshot_terminal(&mut cleared.inner);
        assert_eq!(
            plain_text_url_at_snapshot(&cleared_snap, 0, 4)
                .map(|h| h.url)
                .as_deref(),
            Some("https://fresh.test")
        );
    }

    #[test]
    fn wrapped_sticky_prompt_underlines_pinned_row_and_visible_continuation() {
        let mut wrapped_sticky = crate::test_support::TestTerm::new(12, 3, 100, 16, 8);
        wrapped_sticky.process(
            b"\x1b]133;A\x07https://example.com/long/path\x1b]133;B\x07\r\n\x1b]133;C\x07out1",
        );
        let mut wrapped_snap = crate::snapshot_terminal(&mut wrapped_sticky.inner);
        let sticky_row = crate::sticky_prompt_for_snapshot(&wrapped_sticky.inner, &wrapped_snap)
            .expect("pinned prompt row");
        wrapped_snap.rows[0] = std::sync::Arc::new(sticky_row);

        let from_sticky = plain_text_url_at_snapshot_with_terminal(
            &wrapped_snap,
            Some(&wrapped_sticky.inner),
            0,
            2,
        )
        .expect("url from pinned prompt");
        let from_cont = plain_text_url_at_snapshot_with_terminal(
            &wrapped_snap,
            Some(&wrapped_sticky.inner),
            1,
            2,
        )
        .expect("url from visible continuation");
        assert_eq!(from_sticky.url, "https://example.com/long/path");
        assert_eq!(from_sticky, from_cont);
        assert_eq!(
            from_sticky.rows,
            vec![
                HoveredUrlRow {
                    screen_row: 0,
                    start_col: 0,
                    end_col: 12,
                },
                HoveredUrlRow {
                    screen_row: 1,
                    start_col: 0,
                    end_col: 5,
                },
            ]
        );
    }
}

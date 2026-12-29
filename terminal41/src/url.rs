//! Best-effort plain-text HTTP and HTTPS URL detection for hovered or clicked
//! terminal lines.
//!
//! Scanning runs on demand over visible `TermSnapshot` rows without storing
//! URL state in the parser or grid. Both hover underlining and Ctrl-click use
//! [`plain_text_url_at_snapshot`] as the single source of truth so underlined
//! spans and clicked targets always agree.
//!
//! Every link click passes through the `OpenLink` confirmation modal, which
//! shows the exact URL before opening it. Relying on that modal as the safety
//! net, this module intentionally favors a small, straightforward scanner over
//! corner-case fidelity:
//! - Only ASCII `http://` and `https://` URLs are matched. Scanning stops at
//!   whitespace, non-ASCII cells (stopping at terminal borders, icons, and
//!   combining-mark/emoji graphemes without a Unicode delimiter table or
//!   mid-cell splitting), and common delimiters while allowing balanced `()`
//!   and `[]`.
//! - Trailing prose punctuation (`. , : ; ! ?`) is always trimmed. Explicit
//!   wrapper delimiters (quotes, angle brackets, Markdown links) do not disable
//!   trimming, and unmatched closing delimiters inside `userinfo@host` are not
//!   special-cased.
//! - Explicit `OSC 8` hyperlinks, `SGR 8` hidden cells, `OSC 66` scaled text
//!   (`TextSlice`), non-ASCII cells, and orphaned empty cells act as plain
//!   whitespace boundaries for auto-detection, with no cross-delimiter barrier
//!   tracking and no skipping of `OSC 66` lower slices across wrapped lines.
//!   (`OSC 8` links still take precedence via the hyperlink lookup path.)
//! - Soft-wrapped rows are joined only within the visible viewport and visible
//!   columns, and pinned prompt rows (`sticky_prompt`) are isolated from
//!   unrelated viewport rows. URLs cut off at a viewport row or column edge are
//!   detected from whatever portion is visible, without scanning offscreen rows
//!   or adding an artificial mid-viewport scan-window cap (a zero-alloc `://`
//!   prefilter skips non-URL lines).
//! - `DEC` double-height rows are scanned per row without projecting hover
//!   underlines onto a paired bottom row.

use std::net::Ipv6Addr;
use std::ops::Range;
use std::sync::Arc;

use font41::attrs::CellAttrs;
use osc41::hyperlink::MAX_URI_BYTES;
use smol_str::SmolStr;

use crate::LineAttr;
use crate::RowSnapshot;
use crate::TermSnapshot;
use crate::TextSlice;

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
    let bytes = text.as_bytes();
    let mut urls = Vec::new();
    let mut pos = 0;
    // End of the most recent scan that consumed no closing `)` or `]`. Later
    // schemes starting before `flat_end` stop at the same offset, avoiding
    // redundant scans on flat repeated schemes while oversized tokens
    // (`> MAX_URI_BYTES`) are skipped in one step.
    let mut flat_end = 0;

    while pos < bytes.len() {
        let Some(rel) = find_next_scheme_colon(&bytes[pos..]) else {
            break;
        };
        let colon = pos + rel;
        let after_scheme = colon + 3;
        let Some(start) = scheme_start_before_colon(bytes, colon) else {
            pos = after_scheme;
            continue;
        };

        let raw_end = if after_scheme < flat_end {
            flat_end
        } else {
            let scan = scan_url_end(bytes, after_scheme);
            if !scan.saw_close {
                flat_end = scan.end;
            }
            scan.end
        };
        let end = (start + trim_trailing_punctuation(&bytes[start..raw_end])).max(after_scheme);
        let candidate = &text[start..end];
        if candidate.len() > MAX_URI_BYTES {
            pos = raw_end.max(after_scheme);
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
    bytes: &[u8],
    colon: usize,
) -> Option<usize> {
    let scheme_len = if colon >= 5 && bytes[colon - 5..colon].eq_ignore_ascii_case(b"https") {
        5
    } else if colon >= 4 && bytes[colon - 4..colon].eq_ignore_ascii_case(b"http") {
        4
    } else {
        return None;
    };
    let start = colon - scheme_len;
    if start > 0 && is_disallowed_left_boundary(bytes[start - 1]) {
        return None;
    }
    Some(start)
}

fn is_disallowed_left_boundary(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_')
}

fn is_url_byte(b: u8) -> bool {
    b > b' '
        && b < 0x7F
        && !matches!(
            b,
            b'<' | b'>' | b'"' | b'\'' | b'`' | b'{' | b'}' | b'|' | b'^' | b'\\'
        )
}

struct UrlEndScan {
    end: usize,
    saw_close: bool,
}

/// Scan forward over ASCII URL bytes, keeping balanced `()` and `[]` and
/// stopping at unmatched closing delimiters or non-URL bytes.
fn scan_url_end(
    bytes: &[u8],
    start: usize,
) -> UrlEndScan {
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut saw_close = false;
    let mut idx = start;
    while idx < bytes.len() {
        let b = bytes[idx];
        match b {
            b'(' => paren_depth += 1,
            b')' => {
                if paren_depth == 0 {
                    break;
                }
                saw_close = true;
                paren_depth -= 1;
            }
            b'[' => bracket_depth += 1,
            b']' => {
                if bracket_depth == 0 {
                    break;
                }
                saw_close = true;
                bracket_depth -= 1;
            }
            _ if !is_url_byte(b) => break,
            _ => {}
        }
        idx += 1;
    }
    UrlEndScan {
        end: idx,
        saw_close,
    }
}

fn trim_trailing_punctuation(raw: &[u8]) -> usize {
    let mut end = raw.len();
    while end > 0 && matches!(raw[end - 1], b'.' | b',' | b':' | b';' | b'!' | b'?') {
        end -= 1;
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
    if port.is_some_and(|p| !is_valid_port(p)) {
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
    after_close.is_empty() || after_close.strip_prefix(':').is_some_and(is_valid_port)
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

#[derive(Clone, Copy)]
struct LogicalCellSpan {
    screen_row: u32,
    cols: (u32, u32),
    bytes: (usize, usize),
}

struct LogicalLine {
    text: String,
    cells: Vec<LogicalCellSpan>,
}

enum RowCell<'a> {
    Boundary,
    Text {
        screen_row: u32,
        start_col: u32,
        end_col: u32,
        text: &'a str,
    },
}

struct RowCellIter<'a> {
    rows: &'a [Arc<RowSnapshot>],
    viewport_cols: u32,
    row_idx: usize,
    col: usize,
    row_limit: usize,
}

impl<'a> RowCellIter<'a> {
    fn new(
        rows: &'a [Arc<RowSnapshot>],
        viewport_cols: u32,
    ) -> Self {
        let row_limit = rows
            .first()
            .map_or(0, |row| row_scan_limit(row, viewport_cols, rows.len() > 1));
        Self {
            rows,
            viewport_cols,
            row_idx: 0,
            col: 0,
            row_limit,
        }
    }
}

impl<'a> Iterator for RowCellIter<'a> {
    type Item = RowCell<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.row_idx < self.rows.len() {
            let row = &self.rows[self.row_idx];
            if self.col >= self.row_limit {
                self.row_idx += 1;
                self.col = 0;
                self.row_limit = self.rows.get(self.row_idx).map_or(0, |next| {
                    let continues = self.row_idx + 1 < self.rows.len();
                    row_scan_limit(next, self.viewport_cols, continues)
                });
                continue;
            }
            let col = self.col;
            if let Some(slice) = TextSlice::at(&row.sized_text, col) {
                self.col = slice.columns().end.min(self.row_limit).max(col + 1);
                return Some(RowCell::Boundary);
            }
            if is_snapshot_barrier(&row.attrs, &row.has_link, col) {
                self.col = next_cell_col(&row.cells, col, self.row_limit);
                return Some(RowCell::Boundary);
            }
            let cell = &row.cells[col];
            if cell.is_empty() {
                self.col = col + 1;
                return Some(RowCell::Boundary);
            }
            let end = next_cell_col(&row.cells, col, self.row_limit);
            self.col = end;
            let piece = font41::drcs_cell_text(cell);
            if piece.is_empty() || !piece.is_ascii() {
                return Some(RowCell::Boundary);
            }
            return Some(RowCell::Text {
                screen_row: row.screen_row,
                start_col: col as u32,
                end_col: end as u32,
                text: piece,
            });
        }
        None
    }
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
    !anchor.is_ascii() && right.is_empty()
}

fn next_cell_col(
    cells: &[SmolStr],
    col: usize,
    limit: usize,
) -> usize {
    if is_wide_anchor_at(cells, col) {
        (col + 2).min(limit)
    } else {
        col + 1
    }
}

fn visible_display_cols(
    line_attr: LineAttr,
    viewport_cols: u32,
    cell_count: usize,
) -> usize {
    line_attr.display_cols(viewport_cols).min(cell_count as u32) as usize
}

fn row_scan_limit(
    row: &RowSnapshot,
    viewport_cols: u32,
    continues: bool,
) -> usize {
    let display_cols = visible_display_cols(row.line_attr, viewport_cols, row.cells.len());
    if continues {
        let wrapped_limit = row.selection_row.as_ref().map_or(row.cells.len(), |cap| {
            cap.text_row(row).wrapped_text_limit()
        });
        wrapped_limit.min(display_cols)
    } else {
        display_cols
    }
}

fn is_snapshot_barrier(
    attrs: &[CellAttrs],
    has_link: &[bool],
    col: usize,
) -> bool {
    has_link.get(col).copied().unwrap_or(false)
        || attrs
            .get(col)
            .is_some_and(|attr| attr.contains(CellAttrs::HIDDEN))
}

/// Zero-allocation prefilter for `://` across `rows` so hover lookups over
/// non-URL lines skip building `LogicalLine`.
fn rows_contain_scheme(
    rows: &[Arc<RowSnapshot>],
    viewport_cols: u32,
) -> bool {
    let mut matched = 0u8;
    for cell in RowCellIter::new(rows, viewport_cols) {
        match cell {
            RowCell::Boundary => matched = 0,
            RowCell::Text { text, .. } => {
                for &b in text.as_bytes() {
                    if matched == 0 {
                        if b == b':' {
                            matched = 1;
                        }
                    } else if b == b'/' {
                        matched += 1;
                        if matched == 3 {
                            return true;
                        }
                    } else {
                        matched = u8::from(b == b':');
                    }
                }
            }
        }
    }
    false
}

fn assemble_logical_line(
    rows: &[Arc<RowSnapshot>],
    viewport_cols: u32,
) -> LogicalLine {
    let mut text = String::new();
    let mut cells = Vec::new();
    for cell in RowCellIter::new(rows, viewport_cols) {
        match cell {
            RowCell::Boundary => text.push(' '),
            RowCell::Text {
                screen_row,
                start_col,
                end_col,
                text: piece,
            } => {
                let start_byte = text.len();
                text.push_str(piece);
                let end_byte = text.len();
                cells.push(LogicalCellSpan {
                    screen_row,
                    cols: (start_col, end_col),
                    bytes: (start_byte, end_byte),
                });
            }
        }
    }
    LogicalLine { text, cells }
}

fn match_url_at_point(
    rows: &[Arc<RowSnapshot>],
    viewport_cols: u32,
    target_row: u32,
    target_col: u32,
) -> Option<HoveredUrl> {
    if !rows_contain_scheme(rows, viewport_cols) {
        return None;
    }
    let line = assemble_logical_line(rows, viewport_cols);
    let target_cell = line.cells.iter().find(|cell| {
        cell.screen_row == target_row && target_col >= cell.cols.0 && target_col < cell.cols.1
    })?;
    let urls = find_urls_in_text(&line.text);
    let mut cell_idx = 0usize;
    for span in urls {
        while cell_idx < line.cells.len() && line.cells[cell_idx].bytes.1 <= span.start {
            cell_idx += 1;
        }
        if target_cell.bytes.0 < span.end && target_cell.bytes.1 > span.start {
            let mut row_spans: Vec<HoveredUrlRow> = Vec::new();
            let mut cursor = cell_idx;
            while cursor < line.cells.len() && line.cells[cursor].bytes.0 < span.end {
                let cell = line.cells[cursor];
                match row_spans.last_mut() {
                    Some(prev)
                        if prev.screen_row == cell.screen_row && prev.end_col == cell.cols.0 =>
                    {
                        prev.end_col = cell.cols.1;
                    }
                    _ => row_spans.push(HoveredUrlRow {
                        screen_row: cell.screen_row,
                        start_col: cell.cols.0,
                        end_col: cell.cols.1,
                    }),
                }
                cursor += 1;
            }
            return Some(HoveredUrl {
                url: line.text[span].to_owned(),
                rows: row_spans,
            });
        }
    }
    None
}

fn logical_col_for_row(
    line_attr: LineAttr,
    viewport_cols: u32,
    cell_count: usize,
    physical_col: u32,
) -> Option<u32> {
    if physical_col >= viewport_cols {
        return None;
    }
    let logical_col = physical_col / u32::from(line_attr.text_layout().0.columns_per_cell());
    let display_cols = visible_display_cols(line_attr, viewport_cols, cell_count) as u32;
    (logical_col < display_cols).then_some(logical_col)
}

fn anchor_col_for_cells(
    cells: &[SmolStr],
    logical_col: u32,
) -> u32 {
    if logical_col > 0 && is_wide_anchor_at(cells, logical_col as usize - 1) {
        logical_col - 1
    } else {
        logical_col
    }
}

fn can_join_snapshot_rows(
    snapshot: &TermSnapshot,
    prev: &RowSnapshot,
    next: &RowSnapshot,
) -> bool {
    if prev.block_separator
        || next.block_separator
        || prev.sticky_prompt != next.sticky_prompt
        || snapshot.status_line_row == Some(prev.screen_row)
        || snapshot.status_line_row == Some(next.screen_row)
        || prev.screen_row.checked_add(1) != Some(next.screen_row)
    {
        return false;
    }
    let (Some(prev_cap), Some(next_cap)) = (&prev.selection_row, &next.selection_row) else {
        return false;
    };
    prev_cap.is_wrapped() && prev_cap.row_id().checked_add(1) == Some(next_cap.row_id())
}

fn collect_snapshot_rows(
    snapshot: &TermSnapshot,
    clicked_idx: usize,
) -> &[Arc<RowSnapshot>] {
    let mut start_idx = clicked_idx;
    while start_idx > 0
        && can_join_snapshot_rows(
            snapshot,
            &snapshot.rows[start_idx - 1],
            &snapshot.rows[start_idx],
        )
    {
        start_idx -= 1;
    }
    let mut end_idx = clicked_idx;
    while end_idx + 1 < snapshot.rows.len()
        && can_join_snapshot_rows(
            snapshot,
            &snapshot.rows[end_idx],
            &snapshot.rows[end_idx + 1],
        )
    {
        end_idx += 1;
    }
    &snapshot.rows[start_idx..=end_idx]
}

/// Resolve a plain-text URL and its visible row spans at
/// `(screen_row, physical_col)` in a presented `TermSnapshot`.
pub fn plain_text_url_at_snapshot(
    snapshot: &TermSnapshot,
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
    let logical_col = logical_col_for_row(
        clicked.line_attr,
        snapshot.viewport_cols,
        clicked.cells.len(),
        physical_col,
    )?;
    if TextSlice::at(&clicked.sized_text, logical_col as usize).is_some() {
        return None;
    }
    let anchor_col = anchor_col_for_cells(&clicked.cells, logical_col);
    if is_snapshot_barrier(&clicked.attrs, &clicked.has_link, anchor_col as usize) {
        return None;
    }
    let rows = collect_snapshot_rows(snapshot, clicked_idx);
    match_url_at_point(rows, snapshot.viewport_cols, screen_row, anchor_col)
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
    fn trims_trailing_punctuation_and_balances_parens_and_brackets() {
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
        assert_eq!(
            found("['https://one.test/a','https://two.test/b']"),
            vec!["https://one.test/a", "https://two.test/b"]
        );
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
    }

    #[test]
    fn supports_ipv6_userinfo_and_stops_at_non_ascii_decorations() {
        assert_eq!(
            found("https://[::1]:8443/api and http://[fe80::1%25eth0]/"),
            vec!["https://[::1]:8443/api", "http://[fe80::1%25eth0]/"]
        );
        assert_eq!(
            found("https://user:pass@example.com/path"),
            vec!["https://user:pass@example.com/path"]
        );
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
        assert!(found("http://[fe80::1%eth%bad]/").is_empty());
        assert!(found("http://[fe80::1%25]/").is_empty());
    }

    #[test]
    fn enforces_max_uri_bytes_and_recovers_after_malformed_candidates() {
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

        assert_eq!(
            found("https://bad:99999,https://example.com"),
            vec!["https://example.com"]
        );
        let repeated = format!("{} https://ok.test", "https://".repeat(400));
        assert_eq!(found(&repeated), vec!["https://ok.test"]);
        let repeated_open = format!("{} https://ok.test", "https://(".repeat(400));
        assert_eq!(found(&repeated_open), vec!["https://ok.test"]);

        // An oversized wrapped URL fully visible in a large viewport is
        // rejected consistently whether hovering its start or its tail.
        let mut oversized = crate::test_support::TestTerm::new(128, 36, 100, 16, 8);
        let embedded = format!(
            "https://outer.test/({})?to=https://inner.test/{}",
            "a".repeat(120),
            "b".repeat(MAX_URI_BYTES - 30)
        );
        oversized.process(format!("\x1b[?1049h{embedded}").as_bytes());
        let oversized_snap = crate::snapshot_terminal(&mut oversized.inner);
        let tail_row = (embedded.len() / 128) as u32;
        assert_eq!(plain_text_url_at_snapshot(&oversized_snap, 0, 4), None);
        assert_eq!(
            plain_text_url_at_snapshot(&oversized_snap, tail_row, 2),
            None
        );
    }

    #[test]
    fn snapshot_lookup_resolves_soft_wrapped_urls() {
        let mut term = crate::test_support::TestTerm::new(20, 6, 100, 16, 8);
        let url = "https://example.com/wrapped/path";
        term.process(format!("\x1b[?1049hSee {url} end").as_bytes());
        let snap = crate::snapshot_terminal(&mut term.inner);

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
    fn viewport_cutoff_detects_visible_portion_without_walking_offscreen() {
        let mut term = crate::test_support::TestTerm::new(20, 2, 100, 16, 8);
        term.process(b"top\r\nhttps://example.com/long/wrapped/path\r\nbottom");
        term.inner.scroll_viewport_up(2);
        let snap = crate::snapshot_terminal(&mut term.inner);

        let hovered = plain_text_url_at_snapshot(&snap, 1, 2).expect("visible prefix");
        assert_eq!(hovered.url, "https://example.com/");
        assert_eq!(
            hovered.rows,
            vec![HoveredUrlRow {
                screen_row: 1,
                start_col: 0,
                end_col: 20,
            }]
        );

        // A URL starting on row 0 whose predecessor scrolled offscreen still
        // detects any URL visible on row 0.
        let mut top = crate::test_support::TestTerm::new(20, 2, 100, 16, 8);
        top.process(b"https://outer.test/?u=https://inner.test/");
        let top_snap = crate::snapshot_terminal(&mut top.inner);
        let col = top_snap.rows[0]
            .cells
            .concat()
            .find("inner")
            .expect("inner url visible") as u32;
        assert_eq!(
            plain_text_url_at_snapshot(&top_snap, 0, col)
                .map(|h| h.url)
                .as_deref(),
            Some("https://inner.test/")
        );

        // A URL cut off by viewport columns (such as a line switched to
        // double-width so trailing columns fall past the right edge) detects
        // only the visible portion.
        let mut col_cut = crate::test_support::TestTerm::new(30, 2, 100, 16, 8);
        col_cut.process(b"\x1b[?1049hhttps://example.com/hidden\x1b#6");
        let cut_snap = crate::snapshot_terminal(&mut col_cut.inner);
        let cut_hovered =
            plain_text_url_at_snapshot(&cut_snap, 0, 4).expect("visible double-width prefix");
        assert_eq!(cut_hovered.url, "https://example");
        assert_eq!(
            cut_hovered.rows,
            vec![HoveredUrlRow {
                screen_row: 0,
                start_col: 0,
                end_col: 15,
            }]
        );
    }

    #[test]
    fn osc8_hidden_non_ascii_graphemes_and_empty_cells_act_as_boundaries() {
        let mut term = crate::test_support::TestTerm::new(80, 4, 100, 16, 8);
        term.process(
            "\x1b[?1049h\x1b]8;;https://osc.test\x1b\\https://plain.test\x1b]8;;\x1b\\\r\n\
              [\x1b]8;;https://osc.test\x1b\\label\x1b]8;;\x1b\\](https://two.test/b)\r\n\
              https://left.test/\x1b[8mx\x1b[28mhttps://right.test/\r\n\
              https://example.com/a\u{0301}"
                .as_bytes(),
        );
        let mut snap = crate::snapshot_terminal(&mut term.inner);

        assert!(snap.rows[0].has_link[0]);
        assert_eq!(plain_text_url_at_snapshot(&snap, 0, 0), None);

        let two_col = snap.rows[1]
            .cells
            .concat()
            .find("two")
            .expect("second url visible") as u32;
        assert_eq!(
            plain_text_url_at_snapshot(&snap, 1, two_col)
                .map(|h| h.url)
                .as_deref(),
            Some("https://two.test/b")
        );

        let right_col = snap.rows[2]
            .cells
            .concat()
            .find("right")
            .expect("right url visible") as u32;
        assert_eq!(
            plain_text_url_at_snapshot(&snap, 2, 4)
                .map(|h| h.url)
                .as_deref(),
            Some("https://left.test/")
        );
        assert_eq!(plain_text_url_at_snapshot(&snap, 2, 18), None);
        assert_eq!(
            plain_text_url_at_snapshot(&snap, 2, right_col)
                .map(|h| h.url)
                .as_deref(),
            Some("https://right.test/")
        );

        // Combining-mark graphemes starting with an ASCII base act as
        // whole-cell boundaries instead of stripping the combining mark and
        // underlining the accented cell.
        let accented = plain_text_url_at_snapshot(&snap, 3, 4).expect("url before accented cell");
        assert_eq!(accented.url, "https://example.com/");
        assert_eq!(
            accented.rows,
            vec![HoveredUrlRow {
                screen_row: 3,
                start_col: 0,
                end_col: 20,
            }]
        );
        assert_eq!(plain_text_url_at_snapshot(&snap, 3, 20), None);

        // An orphaned empty cell breaks the URL rather than splicing across it.
        Arc::make_mut(&mut snap.rows[3]).cells[11] = SmolStr::default();
        assert_eq!(
            plain_text_url_at_snapshot(&snap, 3, 4)
                .map(|h| h.url)
                .as_deref(),
            Some("https://exa")
        );
    }

    #[test]
    fn double_width_status_line_and_osc66_cells_are_handled() {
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

        let status_row = snap.status_line_row.expect("status line present");
        assert_eq!(plain_text_url_at_snapshot(&snap, status_row, 2), None);

        // Plain-text URLs rendered via OSC 66 are skipped by auto-detection.
        let mut scaled = crate::test_support::TestTerm::new(40, 4, 100, 16, 8);
        scaled.process(b"\x1b[?1049h\x1b]66;s=2;https://scaled.test\x07");
        let scaled_snap = crate::snapshot_terminal(&mut scaled.inner);
        assert_eq!(plain_text_url_at_snapshot(&scaled_snap, 0, 2), None);
    }

    #[test]
    fn pinned_prompt_rows_are_isolated_from_viewport_wrapping() {
        let mut wrapped_sticky = crate::test_support::TestTerm::new(20, 3, 100, 16, 8);
        wrapped_sticky.process(
            b"\x1b]133;A\x07https://prompt.test/long/path\x1b]133;B\x07\r\n\x1b]133;C\x07out1\r\nout2",
        );
        let mut snap = crate::snapshot_terminal(&mut wrapped_sticky.inner);
        let sticky_row = crate::sticky_prompt_for_snapshot(&wrapped_sticky.inner, &snap)
            .expect("pinned prompt row");
        snap.rows[0] = std::sync::Arc::new(sticky_row);

        // Clicking or hovering the pinned prompt row only detects what is
        // visible in that prompt row, without wrapping into row 1.
        let from_sticky = plain_text_url_at_snapshot(&snap, 0, 2).expect("visible prompt prefix");
        assert_eq!(from_sticky.url, "https://prompt.test/");
        assert_eq!(
            from_sticky.rows,
            vec![HoveredUrlRow {
                screen_row: 0,
                start_col: 0,
                end_col: 20,
            }]
        );
        // Row 1 does not wrap backward into the pinned prompt row.
        assert_eq!(plain_text_url_at_snapshot(&snap, 1, 2), None);
    }
}

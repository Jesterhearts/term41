//! Byte-level matching and recovery for terminal query replies.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::io::Write;
use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use crate::capabilities;
use crate::reply_bytes::Utf8Boundary;

pub(crate) struct Query {
    request: Cow<'static, [u8]>,
    pub(super) reply: Reply,
}

impl Query {
    pub(crate) const CLIPBOARD: Self = Self::new(b"\x1b]52;c;?\x07", Reply::Osc52);
    pub(crate) const CONFORMANCE_LEVEL: Self =
        Self::new(b"\x1bP$q\"p\x1b\\", Reply::Dcs(DECRQSS_REPLIES));
    pub(crate) const CURSOR_INFORMATION: Self = Self::new(b"\x1b[1$w", Reply::Dcs(&[b"1$u"]));
    pub(crate) const CURSOR_POSITION: Self = Self::new(b"\x1b[6n", Reply::CursorPosition);
    pub(crate) const DA1: Self = Self::new(demos41::DA1, Reply::Da1);
    pub(crate) const DEVICE_STATUS: Self = Self::csi(b"\x1b[5n", b"", b"n");
    pub(crate) const EXTENDED_CURSOR_POSITION: Self = Self::csi(b"\x1b[?6n", b"?", b"R");
    pub(crate) const RGB_COLOR_TABLE: Self = Self::new(b"\x1b[2;2$u", Reply::Dcs(&[b"2$s"]));
    pub(crate) const SECURE_RESET: Self = Self::csi(b"\x1b[41+p", b"41", b"*q");
    pub(crate) const TAB_STOPS: Self = Self::new(b"\x1b[2$w", Reply::Dcs(&[b"2$u"]));
    pub(crate) const TERMINAL_STATE: Self = Self::new(b"\x1b[1$u", Reply::Dcs(&[b"1$s"]));

    const fn new(
        request: &'static [u8],
        reply: Reply,
    ) -> Self {
        Self {
            request: Cow::Borrowed(request),
            reply,
        }
    }

    const fn csi(
        request: &'static [u8],
        prefix: &'static [u8],
        suffix: &'static [u8],
    ) -> Self {
        Self::new(
            request,
            Reply::Csi {
                prefix: Cow::Borrowed(prefix),
                suffix,
            },
        )
    }

    pub(crate) fn private_mode(mode: u16) -> Self {
        Self {
            request: Cow::Owned(format!("\x1b[?{mode}$p").into_bytes()),
            reply: Reply::Csi {
                prefix: Cow::Owned(format!("?{mode};").into_bytes()),
                suffix: b"$y",
            },
        }
    }

    pub(crate) fn request(&self) -> &[u8] {
        &self.request
    }

    pub(crate) fn send(
        &self,
        out: &mut impl Write,
    ) -> io::Result<()> {
        out.write_all(self.request())?;
        out.flush()
    }
}

pub(super) enum Reply {
    Da1,
    CursorPosition,
    Csi {
        prefix: Cow<'static, [u8]>,
        suffix: &'static [u8],
    },
    Dcs(&'static [&'static [u8]]),
    Osc52,
}

pub(super) const CLIPBOARD_REPLY_LIMIT: usize = 64 * 1024;
pub(super) const REPLY_RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const CLIPBOARD_HEADER: &[u8] = b"\x1b]52;";
pub(super) const CLIPBOARD_REPLY_HEADERS: &[&[u8]] = &[CLIPBOARD_HEADER, b"\x9d52;"];
const DECRQSS_REPLIES: &[&[u8]] = &[b"0$r", b"1$r"];
const DCS_REPLY_PREFIXES: &[&[u8]] = &[
    b"0$r", b"1$r", b"1$u", b"2$u", b"1$s", b"2$s", b"0+r", b"1+r",
];
const DCS_INTRODUCERS: &[&[u8]] = &[b"\x1bP", b"\x90"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StringReplyKind {
    Clipboard,
    Dcs,
}

#[derive(Default)]
struct StringEnd {
    escaped: bool,
    utf8: Utf8Boundary,
}

impl StringEnd {
    fn push(
        &mut self,
        byte: u8,
        kind: StringReplyKind,
    ) -> (bool, bool) {
        let continuation = self.utf8.continuation(byte);
        let finished = (byte == 0x9c && !continuation)
            || (self.escaped && byte == b'\\')
            || match kind {
                StringReplyKind::Clipboard => byte == 7,
                StringReplyKind::Dcs => matches!(byte, 0x18 | 0x1a),
            };
        self.escaped = byte == 0x1b;
        (finished, continuation)
    }
}

struct StringReplyNesting {
    outer: StringReplyKind,
    nested: Vec<StringReplyKind>,
    end: StringEnd,
    header: Vec<u8>,
}

impl StringReplyNesting {
    fn new(outer: StringReplyKind) -> Self {
        Self {
            outer,
            nested: Vec::new(),
            end: StringEnd::default(),
            header: Vec::new(),
        }
    }

    fn push(
        &mut self,
        byte: u8,
    ) -> bool {
        let active = self.nested.last().copied().unwrap_or(self.outer);
        // A completed header or terminator ends at a character boundary,
        // so the same byte tracker can follow every level of nesting.
        let (finished, continuation) = self.end.push(byte, active);
        if finished {
            self.header.clear();
            return self.nested.pop().is_none();
        }
        if let Some(kind) = self.nested_header(byte, continuation) {
            self.nested.push(kind);
        }
        false
    }

    fn nested_header(
        &mut self,
        byte: u8,
        continuation: bool,
    ) -> Option<StringReplyKind> {
        if byte == 0x1b || (!continuation && matches!(byte, 0x90 | 0x9d)) {
            self.header.clear();
        } else if self.header.is_empty() {
            return None;
        }
        self.header.push(byte);
        let kind = match match_header(&self.header, ReplyHeaders::ClipboardAndDcs) {
            HeaderMatch::Prefix(_) => return None,
            HeaderMatch::Complete(kind) => Some(kind),
            HeaderMatch::Input => None,
        };
        self.header.clear();
        kind
    }
}

#[derive(Default)]
pub(super) struct ReplyTail {
    pending: VecDeque<PendingReply>,
}

struct PendingReply {
    nesting: StringReplyNesting,
    deadline: Instant,
}

impl ReplyTail {
    pub(super) fn start(
        &mut self,
        kind: StringReplyKind,
    ) {
        self.start_until(kind, Instant::now() + REPLY_RECOVERY_TIMEOUT);
    }

    pub(super) fn start_until(
        &mut self,
        kind: StringReplyKind,
        deadline: Instant,
    ) {
        self.pending.push_back(PendingReply {
            nesting: StringReplyNesting::new(kind),
            deadline,
        });
    }

    #[cfg(unix)]
    pub(super) fn drain_buffered(
        &mut self,
        kind: StringReplyKind,
        unread: &mut VecDeque<u8>,
    ) -> io::Result<()> {
        // The bytes kept before the probe's reply belong to an older frame.
        // Finish any probe tails first once we return to the live stream.
        let mut buffered = Self::default();
        buffered.start(kind);
        let bytes = unread.make_contiguous();
        let consumed = bytes.len() - buffered.discard(bytes)?.len();
        unread.drain(..consumed);
        self.pending.append(&mut buffered.pending);
        Ok(())
    }

    pub(super) fn begin_frame(
        &mut self,
        reply: &Reply,
        kind: StringReplyKind,
        header: Vec<u8>,
    ) -> Option<StringReplyFrame> {
        if !reply.expects_string(kind, &header) {
            self.start(kind);
            return None;
        }
        Some(StringReplyFrame::new(kind, header))
    }

    pub(super) fn finish_read(
        &mut self,
        deadline: Instant,
        frame: Option<StringReplyFrame>,
    ) -> io::Result<()> {
        self.wait_until(deadline)?;
        if let Some(frame) = frame {
            let is_clipboard = frame.nesting.outer == StringReplyKind::Clipboard;
            self.drain_frame(frame);
            if is_clipboard {
                return Err(incomplete_clipboard_reply());
            }
        }
        Ok(())
    }

    pub(super) fn drain_frame(
        &mut self,
        frame: StringReplyFrame,
    ) {
        self.pending.push_back(PendingReply {
            nesting: frame.nesting,
            deadline: Instant::now() + REPLY_RECOVERY_TIMEOUT,
        });
    }

    pub(super) fn collect_frame(
        &mut self,
        frame: &mut Option<StringReplyFrame>,
        bytes: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        let current = frame.as_mut().expect("active reply frame");
        for (index, &byte) in bytes.iter().enumerate() {
            let complete = current.nesting.push(byte);
            if current.bytes.len() == CLIPBOARD_REPLY_LIMIT {
                let overflow = frame.take().unwrap();
                if !complete {
                    self.drain_frame(overflow);
                    // A console event can carry the rest of a UTF-8 character.
                    self.discard(&bytes[index + 1..])?;
                }
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "terminal reply truncated",
                ));
            }
            current.bytes.push(byte);
            if complete {
                return Ok(Some(frame.take().unwrap().finish()));
            }
        }
        Ok(None)
    }

    pub(super) fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn wait_until(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let Some(tail) = self.pending.front() else {
            return Ok(deadline);
        };
        if Instant::now() >= tail.deadline {
            return Err(incomplete_reply_recovery(tail.nesting.outer));
        }
        Ok(deadline.min(tail.deadline))
    }

    pub(super) fn discard<'a>(
        &mut self,
        bytes: &'a [u8],
    ) -> io::Result<&'a [u8]> {
        if !self.is_pending() {
            return Ok(bytes);
        }
        let now = Instant::now();
        for (index, &byte) in bytes.iter().enumerate() {
            let Some(tail) = self.pending.front_mut() else {
                return Ok(&bytes[index..]);
            };
            if now >= tail.deadline {
                return Err(incomplete_reply_recovery(tail.nesting.outer));
            }
            if tail.nesting.push(byte) {
                self.pending.pop_front();
            }
        }
        self.wait_until(now)?;
        Ok(&[])
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReplyHeaders {
    #[cfg(unix)]
    Clipboard,
    ClipboardAndDcs,
}

pub(super) enum HeaderMatch {
    Input,
    Prefix(StringReplyKind),
    Complete(StringReplyKind),
}

pub(super) fn match_header(
    bytes: &[u8],
    headers: ReplyHeaders,
) -> HeaderMatch {
    if let Some((kind, len)) = string_reply_header(bytes, Utf8Boundary::default())
        && len == bytes.len()
        && (kind == StringReplyKind::Clipboard || matches!(headers, ReplyHeaders::ClipboardAndDcs))
    {
        return HeaderMatch::Complete(kind);
    }
    if clipboard_header_prefix(bytes) {
        HeaderMatch::Prefix(StringReplyKind::Clipboard)
    } else if matches!(headers, ReplyHeaders::ClipboardAndDcs) && dcs_header_prefix(bytes) {
        HeaderMatch::Prefix(StringReplyKind::Dcs)
    } else {
        HeaderMatch::Input
    }
}

#[derive(Clone, Copy)]
pub(super) struct HeaderTiming {
    pub escape: Duration,
    pub partial: Duration,
    pub require_clipboard: bool,
}

#[derive(Clone, Copy)]
pub(super) enum HeaderRecovery {
    Release(Instant),
    IncompleteClipboard(Instant),
}

impl HeaderRecovery {
    pub(super) fn hold(
        bytes: &[u8],
        kind: StringReplyKind,
        timing: HeaderTiming,
        now: Instant,
    ) -> Self {
        if bytes == b"\x1b" {
            Self::Release(now + timing.escape)
        } else if kind == StringReplyKind::Clipboard && timing.require_clipboard {
            Self::IncompleteClipboard(now + timing.partial)
        } else {
            Self::Release(now + timing.partial)
        }
    }

    pub(super) fn wait_until(
        self,
        deadline: Instant,
        now: Instant,
    ) -> io::Result<Instant> {
        match self {
            Self::Release(until) => Ok(deadline.min(until)),
            Self::IncompleteClipboard(until) if now < until => Ok(deadline.min(until)),
            Self::IncompleteClipboard(_) => {
                Err(incomplete_reply_recovery(StringReplyKind::Clipboard))
            }
        }
    }

    pub(super) fn can_release(
        self,
        now: Instant,
    ) -> bool {
        matches!(self, Self::Release(until) if now >= until)
    }
}

pub(super) struct ReplyPrefixBuffer<T> {
    bytes: Vec<u8>,
    items: Vec<T>,
    recovery: Option<HeaderRecovery>,
}

impl<T> Default for ReplyPrefixBuffer<T> {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            items: Vec::new(),
            recovery: None,
        }
    }
}

pub(super) struct PrefixStep<T> {
    pub released: Vec<T>,
    pub input: Option<T>,
    pub reply: Option<(StringReplyKind, Vec<u8>)>,
}

impl<T> ReplyPrefixBuffer<T> {
    #[cfg(unix)]
    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    pub(super) fn into_input(self) -> Vec<T> {
        self.items
    }

    pub(super) fn wait_until(
        &self,
        deadline: Instant,
        now: Instant,
    ) -> io::Result<Instant> {
        self.recovery
            .map_or(Ok(deadline), |recovery| recovery.wait_until(deadline, now))
    }

    pub(super) fn release_expired(
        &mut self,
        now: Instant,
    ) -> Vec<T> {
        if self
            .recovery
            .is_some_and(|recovery| recovery.can_release(now))
        {
            return std::mem::take(self).into_input();
        }
        Vec::new()
    }

    #[cfg(test)]
    pub(super) fn has_prefix(&self) -> bool {
        self.recovery.is_some()
    }

    #[cfg(test)]
    pub(super) fn expire_at(
        &mut self,
        now: Instant,
    ) {
        self.recovery = self.recovery.map(|recovery| match recovery {
            HeaderRecovery::Release(_) => HeaderRecovery::Release(now),
            HeaderRecovery::IncompleteClipboard(_) => HeaderRecovery::IncompleteClipboard(now),
        });
    }

    pub(super) fn push(
        &mut self,
        item: T,
        bytes: &[u8],
        can_start: bool,
        headers: ReplyHeaders,
        timing: HeaderTiming,
        now: Instant,
    ) -> PrefixStep<T> {
        if bytes.is_empty() {
            // Non-key events do not interrupt a console reply header.
            return PrefixStep {
                released: Vec::new(),
                input: Some(item),
                reply: None,
            };
        }
        let mut released = Vec::new();
        self.bytes.extend_from_slice(bytes);
        let mut matched = match_header(&self.bytes, headers);
        if matches!(matched, HeaderMatch::Input) && !self.items.is_empty() {
            // The bytes that broke the match can start a new header.
            released = std::mem::take(&mut self.items);
            self.bytes.clear();
            self.bytes.extend_from_slice(bytes);
            matched = match_header(&self.bytes, headers);
        }
        if self.items.is_empty() && !can_start {
            matched = HeaderMatch::Input;
        }
        let (input, reply) = match matched {
            HeaderMatch::Input => {
                self.bytes.clear();
                self.recovery = None;
                (Some(item), None)
            }
            HeaderMatch::Prefix(kind) => {
                self.recovery = Some(HeaderRecovery::hold(&self.bytes, kind, timing, now));
                self.items.push(item);
                (None, None)
            }
            HeaderMatch::Complete(kind) => {
                self.items.clear();
                self.recovery = None;
                (None, Some((kind, std::mem::take(&mut self.bytes))))
            }
        };
        PrefixStep {
            released,
            input,
            reply,
        }
    }
}

fn clipboard_header_prefix(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && CLIPBOARD_REPLY_HEADERS
            .iter()
            .any(|header| header.starts_with(bytes))
}

fn dcs_header_prefix(bytes: &[u8]) -> bool {
    DCS_INTRODUCERS.iter().any(|introducer| {
        introducer.starts_with(bytes)
            || bytes.strip_prefix(*introducer).is_some_and(|body| {
                DCS_REPLY_PREFIXES
                    .iter()
                    .any(|prefix| prefix.starts_with(body))
            })
    })
}

pub(super) fn incomplete_reply_recovery(kind: StringReplyKind) -> io::Error {
    let name = match kind {
        StringReplyKind::Clipboard => "OSC 52 clipboard",
        StringReplyKind::Dcs => "DCS",
    };
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "{name} reply did not terminate; restart selftest41 after the terminal finishes \
             sending it"
        ),
    )
}

pub(super) fn string_reply_header(
    bytes: &[u8],
    utf8: Utf8Boundary,
) -> Option<(StringReplyKind, usize)> {
    for &header in CLIPBOARD_REPLY_HEADERS {
        if bytes.ends_with(header)
            && (header[0] == 0x1b || !utf8.continuation_at(bytes, bytes.len() - header.len()))
        {
            return Some((StringReplyKind::Clipboard, header.len()));
        }
    }
    for prefix in DCS_REPLY_PREFIXES {
        if let Some(lead) = bytes.strip_suffix(*prefix) {
            for &introducer in DCS_INTRODUCERS {
                if lead.ends_with(introducer)
                    && (introducer[0] == 0x1b
                        || !utf8.continuation_at(lead, lead.len() - introducer.len()))
                {
                    return Some((StringReplyKind::Dcs, introducer.len() + prefix.len()));
                }
            }
        }
    }
    None
}

pub(super) struct StringReplyFrame {
    bytes: Vec<u8>,
    nesting: StringReplyNesting,
}

impl StringReplyFrame {
    pub(super) fn new(
        kind: StringReplyKind,
        header: Vec<u8>,
    ) -> Self {
        Self {
            bytes: header,
            nesting: StringReplyNesting::new(kind),
        }
    }

    fn finish(self) -> Vec<u8> {
        if self.nesting.outer == StringReplyKind::Dcs
            && self
                .bytes
                .last()
                .is_some_and(|byte| matches!(byte, 0x18 | 0x1a))
        {
            return Vec::new();
        }
        self.bytes
    }
}

fn incomplete_clipboard_reply() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "clipboard reply did not terminate")
}

pub(super) enum CursorReportKind {
    Unambiguous,
    Ambiguous,
}

pub(super) fn plain_cursor_report(bytes: &[u8]) -> Option<(CursorReportKind, usize)> {
    let parameters = bytes
        .strip_prefix(b"\x1b[")
        .or_else(|| bytes.strip_prefix(b"\x9b"))?;
    let end = parameters.iter().position(|&byte| byte == b'R')?;
    let separator = parameters[..end].iter().position(|&byte| byte == b';')?;
    let row = &parameters[..separator];
    let column = &parameters[separator + 1..end];
    if row.is_empty() || column.is_empty() || !row.iter().chain(column).all(u8::is_ascii_digit) {
        return None;
    }
    // CSI 1;<modifier>R can also be F3 with modifiers.
    let kind = if row == b"1" {
        CursorReportKind::Ambiguous
    } else {
        CursorReportKind::Unambiguous
    };
    Some((kind, bytes.len() - parameters.len() + end + 1))
}

impl Reply {
    fn expects_string(
        &self,
        kind: StringReplyKind,
        header: &[u8],
    ) -> bool {
        match (self, kind) {
            (Self::Dcs(prefixes), StringReplyKind::Dcs) => {
                prefixes.iter().any(|prefix| header.ends_with(prefix))
            }
            (Self::Osc52, StringReplyKind::Clipboard) => true,
            _ => false,
        }
    }

    fn range(
        &self,
        bytes: &[u8],
        utf8: Utf8Boundary,
    ) -> Option<Range<usize>> {
        let (introducer, c1) = match self {
            Self::Da1 => return capabilities::da1_reply_range(bytes, utf8),
            Self::CursorPosition | Self::Csi { .. } => (b"\x1b[", 0x9b),
            Self::Dcs(_) => (b"\x1bP", 0x90),
            Self::Osc52 => (b"\x1b]", 0x9d),
        };
        for (start, body) in utf8.control_starts(bytes, *introducer, c1) {
            let end = match self {
                Self::CursorPosition => {
                    plain_cursor_report(&bytes[start..]).map(|(_, len)| start + len)
                }
                _ => self.payload_len(&bytes[body..]).map(|len| body + len),
            };
            if let Some(end) = end {
                return Some(start..end);
            }
        }
        None
    }

    fn csi_final(&self) -> Option<u8> {
        match self {
            Self::Da1 => Some(b'c'),
            Self::CursorPosition => Some(b'R'),
            Self::Csi { suffix, .. } => suffix.last().copied(),
            Self::Dcs(_) | Self::Osc52 => None,
        }
    }

    fn payload_len(
        &self,
        payload: &[u8],
    ) -> Option<usize> {
        match self {
            Self::Da1 | Self::CursorPosition => unreachable!(),
            Self::Csi { prefix, suffix } => {
                let rest = payload.strip_prefix(prefix.as_ref())?;
                let params = rest
                    .iter()
                    .take_while(|b| b.is_ascii_digit() || **b == b';')
                    .count();
                if *suffix == b"R" && !rest[..params].contains(&b';') {
                    return None;
                }
                rest[params..]
                    .starts_with(suffix)
                    .then_some(prefix.len() + params + suffix.len())
            }
            Self::Osc52 if !payload.starts_with(b"52;") => None,
            Self::Dcs(prefixes) if !prefixes.iter().any(|prefix| payload.starts_with(prefix)) => {
                None
            }
            Self::Osc52 | Self::Dcs(_) => {
                let mut end = StringEnd::default();
                let kind = if matches!(self, Self::Osc52) {
                    StringReplyKind::Clipboard
                } else {
                    StringReplyKind::Dcs
                };
                for (i, &byte) in payload.iter().enumerate() {
                    if matches!(byte, 0x18 | 0x1a) {
                        return None;
                    }
                    if end.push(byte, kind).0 {
                        return Some(i + 1);
                    }
                }
                None
            }
        }
    }
}

#[derive(Default)]
pub(super) struct CsiReplyScan {
    start: Option<usize>,
}

impl CsiReplyScan {
    pub(super) fn push(
        &mut self,
        reply: &Reply,
        bytes: &[u8],
        continuation: bool,
    ) -> Option<Range<usize>> {
        let index = bytes.len() - 1;
        match bytes[index] {
            0x9b if !continuation => self.start = Some(index),
            b'[' if bytes[..index].ends_with(b"\x1b") => self.start = Some(index - 1),
            0x20..=0x3f => {}
            byte => {
                let start = self.start.take()?;
                if reply.csi_final() == Some(byte) {
                    // Validate only the completed CSI. Earlier input cannot
                    // be part of this reply, even if it contained a CSI.
                    let range = reply.range(&bytes[start..], Utf8Boundary::default())?;
                    return Some(start + range.start..start + range.end);
                }
            }
        }
        None
    }
}

#[test]
fn terminal_replies_leave_unrelated_keys_outside_the_matched_range() {
    let utf8 = Utf8Boundary::default();
    let reply = Query::private_mode(1004).reply;
    let data = b"a\x1b[A\x1b[?2004;1$y\x1b[?1004;2$yq";
    assert_eq!(reply.range(&data[..data.len() - 2], utf8), None);
    assert_eq!(&data[reply.range(data, utf8).unwrap()], b"\x1b[?1004;2$y");

    let reply = Query::TERMINAL_STATE.reply;
    let data = b"a\x1bP1$s\x1b)B\x1b(B\x1b\\q";
    assert_eq!(reply.range(&data[..data.len() - 2], utf8), None);
    assert_eq!(
        &data[reply.range(data, utf8).unwrap()],
        b"\x1bP1$s\x1b)B\x1b(B\x1b\\"
    );
}

#[test]
fn csi_and_dcs_matchers_distinguish_utf8_from_standalone_c1() {
    let utf8 = Utf8Boundary::default();
    let csi = b"\x9b?1004;2$y";
    let reply = Query::private_mode(1004).reply;
    let bytes = [&b"\xc3\x9b?1004;1$y"[..], csi].concat();
    assert_eq!(&bytes[reply.range(&bytes, utf8).unwrap()], csi);

    let dcs = b"\x901$s\xc3\x9cA\x9c";
    let reply = Query::TERMINAL_STATE.reply;
    let bytes = [&b"\xc3\x901$s"[..], dcs].concat();
    assert_eq!(&bytes[reply.range(&bytes, utf8).unwrap()], dcs);
}

#[test]
fn cursor_report_matchers_distinguish_plain_and_private_replies() {
    let utf8 = Utf8Boundary::default();
    let plain = Query::CURSOR_POSITION.reply;
    let private = Query::EXTENDED_CURSOR_POSITION.reply;
    let bytes = b"\x1b[1;R\x1b[;2R\x1b[1;2;3R\x1b[?1;2;3R\x1b[1;2R";
    assert_eq!(&bytes[plain.range(bytes, utf8).unwrap()], b"\x1b[1;2R");
    assert_eq!(&bytes[private.range(bytes, utf8).unwrap()], b"\x1b[?1;2;3R");
}

//! Byte-level matching and recovery for terminal query replies.

use std::borrow::Cow;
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

impl StringReplyKind {
    fn ends(
        self,
        end: &mut StringEnd,
        byte: u8,
    ) -> bool {
        end.push(byte, self == Self::Clipboard)
            || (self == Self::Dcs && matches!(byte, 0x18 | 0x1a))
    }
}

#[derive(Default)]
pub(super) struct StringEnd {
    escaped: bool,
    utf8: Utf8Boundary,
}

impl StringEnd {
    fn push(
        &mut self,
        byte: u8,
        allow_bell: bool,
    ) -> bool {
        let continuation = self.utf8.continuation(byte);
        let finished = (byte == 0x9c && !continuation)
            || (self.escaped && byte == b'\\')
            || (allow_bell && byte == 7);
        self.escaped = byte == 0x1b;
        finished
    }
}

#[derive(Default)]
pub(super) struct ReplyTail {
    pending: Option<(StringReplyKind, StringEnd, Instant)>,
}

impl ReplyTail {
    pub(super) fn start(
        &mut self,
        kind: StringReplyKind,
        end: StringEnd,
    ) {
        self.start_until(kind, end, Instant::now() + REPLY_RECOVERY_TIMEOUT);
    }

    pub(super) fn start_until(
        &mut self,
        kind: StringReplyKind,
        end: StringEnd,
        deadline: Instant,
    ) {
        self.pending = Some((kind, end, deadline));
    }

    pub(super) fn begin_frame(
        &mut self,
        reply: &Reply,
        kind: StringReplyKind,
        header: Vec<u8>,
    ) -> Option<StringReplyFrame> {
        if !reply.expects_string(kind, &header) {
            self.start(kind, StringEnd::default());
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
            if frame.kind == StringReplyKind::Clipboard {
                return Err(incomplete_clipboard_reply());
            }
            self.drain_frame(frame);
        }
        Ok(())
    }

    pub(super) fn drain_frame(
        &mut self,
        frame: StringReplyFrame,
    ) {
        self.start(frame.kind, frame.end);
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn wait_until(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let Some((kind, _, tail_deadline)) = self.pending else {
            return Ok(deadline);
        };
        if Instant::now() >= tail_deadline {
            return Err(incomplete_reply_recovery(kind));
        }
        Ok(deadline.min(tail_deadline))
    }

    pub(super) fn wait_until_with_clipboard_header(
        &self,
        deadline: Instant,
        header_deadline: Option<Instant>,
    ) -> io::Result<Instant> {
        let Some(header_deadline) = header_deadline else {
            return self.wait_until(deadline);
        };
        self.wait_until(clipboard_header_wait_until(deadline, header_deadline)?)
    }

    pub(super) fn discard<'a>(
        &mut self,
        bytes: &'a [u8],
    ) -> io::Result<&'a [u8]> {
        self.wait_until(Instant::now())?;
        let Some((kind, end, _)) = &mut self.pending else {
            return Ok(bytes);
        };
        if let Some(index) = bytes.iter().position(|&byte| kind.ends(end, byte)) {
            self.pending = None;
            Ok(&bytes[index + 1..])
        } else {
            Ok(&[])
        }
    }
}

pub(super) fn clipboard_header_wait_until(
    deadline: Instant,
    header_deadline: Instant,
) -> io::Result<Instant> {
    if Instant::now() >= header_deadline {
        return Err(incomplete_reply_recovery(StringReplyKind::Clipboard));
    }
    Ok(deadline.min(header_deadline))
}

pub(super) fn clipboard_header_prefix(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && CLIPBOARD_REPLY_HEADERS
            .iter()
            .any(|header| header.starts_with(bytes))
}

pub(super) fn dcs_header_prefix(bytes: &[u8]) -> bool {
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
    kind: StringReplyKind,
    end: StringEnd,
    truncated: bool,
}

impl StringReplyFrame {
    pub(super) fn new(
        kind: StringReplyKind,
        header: Vec<u8>,
    ) -> Self {
        Self {
            bytes: header,
            kind,
            end: StringEnd::default(),
            truncated: false,
        }
    }

    pub(super) fn push(
        &mut self,
        byte: u8,
    ) -> bool {
        if self.bytes.len() < CLIPBOARD_REPLY_LIMIT {
            self.bytes.push(byte);
        } else {
            self.truncated = true;
        }
        self.kind.ends(&mut self.end, byte)
    }

    pub(super) fn finish(self) -> io::Result<Vec<u8>> {
        if self.kind == StringReplyKind::Dcs
            && self
                .bytes
                .last()
                .is_some_and(|byte| matches!(byte, 0x18 | 0x1a))
        {
            return Ok(Vec::new());
        }
        if self.truncated {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "terminal reply truncated",
            ));
        }
        Ok(self.bytes)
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
                for (i, &byte) in payload.iter().enumerate() {
                    if matches!(byte, 0x18 | 0x1a) {
                        return None;
                    }
                    if end.push(byte, matches!(self, Self::Osc52)) {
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

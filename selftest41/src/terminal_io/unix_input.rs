use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::Event;
use crossterm::terminal;
use rustix::event::PollFd;
use rustix::event::PollFlags;
use signal_hook::SigId;

use super::CLIPBOARD_REPLY_HEADERS;
use super::CursorReportKind;
use super::PASTE_END;
use super::PASTE_IDLE_TIMEOUT;
use super::PASTE_START;
use super::PasteFraming;
use super::PendingPaste;
use super::REPLY_RECOVERY_TIMEOUT;
use super::Reply;
use super::ReplyTail;
use super::StringEnd;
use super::StringReplyKind;
use super::clipboard_header_prefix;
use super::dcs_header_prefix;
use super::discard_paste;
use super::plain_cursor_report;
use super::read_terminal_reply_from_fd;
use super::string_reply_header;
use crate::reply_bytes::Utf8Boundary;
use crate::termination;
use crate::termination::poll_until;

const ESCAPE_DELAY: Duration = Duration::from_millis(25);
const CLIPBOARD_ESCAPE_DELAY: Duration = Duration::from_millis(250);
const MAX_CSI_BYTES: usize = 1024;
const MAX_PASTE_BYTES: usize = 1024 * 1024;
// Leave room for the longest terminator and one byte to detect overflow.
const MAX_PASTE_FRAME_BYTES: usize = MAX_PASTE_BYTES + b"\x1b[201~".len() + 1;
pub(super) const CAPTURE_BATCH_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct TtyStream {
    // Bytes read beyond a reply boundary still need their original framing.
    pub(super) read_ahead: VecDeque<u8>,
    pub(super) utf8: Utf8Boundary,
}

impl TtyStream {
    pub(super) fn fill_probe_buffer(
        &mut self,
        fd: BorrowedFd<'_>,
        deadline: Instant,
    ) -> io::Result<Option<usize>> {
        let mut bytes = [0; 256];
        let count = read_tty(fd, &mut bytes, deadline)?;
        if let Some(count) = count {
            self.read_ahead.extend(&bytes[..count]);
        }
        Ok(count)
    }

    fn take_read_ahead(
        &mut self,
        output: &mut [u8],
    ) -> usize {
        let count = output.len().min(self.read_ahead.len());
        for (slot, byte) in output.iter_mut().zip(self.read_ahead.drain(..count)) {
            *slot = byte;
        }
        count
    }
}

pub(super) struct Input {
    tty: OwnedFd,
    // Keep read-ahead and bytes skipped by a reply in wire order. Decode only
    // up to the event the caller requested, so a query or raw demo can start
    // without taking bytes away from a key that follows that event.
    unread: VecDeque<u8>,
    decoder: EventDecoder,
    reply_tail: ReplyTail,
    clipboard_capture: ClipboardCapture,
    // Track the physical TTY stream across read-ahead, queries and capture.
    stream: TtyStream,
    // An oversized paste can outlive the probe that started draining it.
    discarded_paste: Option<PendingPaste>,
    resize: UnixStream,
    resize_signal: SigId,
}

impl Input {
    pub(super) fn new() -> io::Result<Self> {
        let stdin = io::stdin();
        // Match Crossterm's raw-mode TTY when standard input is redirected.
        let tty = if stdin.is_terminal() {
            stdin.as_fd().try_clone_to_owned()?
        } else {
            File::open("/dev/tty")?.into()
        };
        Self::from_tty(tty)
    }

    fn from_tty(tty: OwnedFd) -> io::Result<Self> {
        let (resize, notify) = UnixStream::pair()?;
        let resize_signal =
            signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, notify)?;
        Ok(Self {
            tty,
            unread: VecDeque::new(),
            decoder: EventDecoder::default(),
            reply_tail: ReplyTail::default(),
            clipboard_capture: ClipboardCapture::default(),
            stream: TtyStream::default(),
            discarded_paste: None,
            resize,
            resize_signal,
        })
    }

    pub(super) fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<Option<Event>> {
        let deadline = Instant::now() + timeout;
        let mut fds = [
            PollFd::new(&self.tty, PollFlags::IN),
            PollFd::new(&self.resize, PollFlags::IN),
        ];
        let mut bytes = [0; 256];
        loop {
            termination::check()?;
            self.poll_deadline(deadline)?;
            if let Some(event) = self.decoder.next_event(
                &mut self.unread,
                &mut self.reply_tail.clipboard_reply_outstanding,
            )? {
                return Ok(Some(event));
            }
            let wait_until = self.decoder.paste_wait_until(deadline);
            let wait_until = self.decoder.escape_wait_until(wait_until);
            let wait_until = self.poll_deadline(wait_until)?;
            let count = if self.stream.read_ahead.is_empty() {
                let ready = poll_until(&mut fds, wait_until)?;
                self.poll_deadline(deadline)?;
                if !ready {
                    return Ok(self.decoder.finish_escape(wait_until));
                }
                if fds[1].revents().contains(PollFlags::IN) {
                    read(self.resize.as_fd(), &mut bytes)?;
                    let (columns, rows) = terminal::size()?;
                    return Ok(Some(Event::Resize(columns, rows)));
                }
                read(self.tty.as_fd(), &mut bytes)?
            } else {
                self.stream.take_read_ahead(&mut bytes)
            };
            if count == 0 {
                return Err(input_closed());
            }
            self.stream.utf8.advance(&bytes[..count]);
            let bytes = self.reply_tail.discard(&bytes[..count])?;
            self.unread
                .extend(discard_paste(&mut self.discarded_paste, bytes));
        }
    }

    fn poll_deadline(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        self.reply_tail
            .wait_until(self.decoder.recovery_deadline(deadline)?)
    }

    pub(super) fn read_reply(
        &mut self,
        reply: &Reply,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        read_terminal_reply_from_fd(
            self.tty.as_fd(),
            reply,
            deadline,
            &mut self.unread,
            &mut self.reply_tail,
            &mut self.stream,
            &mut self.discarded_paste,
        )
    }

    pub(super) fn capture_bytes(
        &mut self,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        // Each raw demo starts after a complete menu event. If a resize or
        // timeout preceded the transition, any prefix still comes first.
        self.decoder.escape_deadline = None;
        self.decoder.clipboard_prefix_deadline = None;
        while let Some(byte) = self.decoder.prefix.pop() {
            self.unread.push_front(byte);
        }

        let mut captured = Vec::new();
        let mut bytes = [0; 256];
        // If a reply tail is already pending, read-ahead precedes its header.
        let buffered_before_reply = self.reply_tail.is_pending();
        while !self.unread.is_empty() && captured.len() < CAPTURE_BATCH_BYTES {
            // Leave room for a rejected header prefix. If the filter starts
            // draining a reply, process its remaining read-ahead in this batch.
            let remaining = (CAPTURE_BATCH_BYTES - captured.len())
                .saturating_sub(self.clipboard_capture.prefix.len())
                .max(1);
            let count = self.unread.len().min(bytes.len()).min(remaining);
            for (slot, byte) in bytes.iter_mut().zip(self.unread.drain(..count)) {
                *slot = byte;
            }
            if buffered_before_reply {
                captured.extend_from_slice(&bytes[..count]);
            } else {
                self.clipboard_capture.append(
                    &mut self.reply_tail,
                    &bytes[..count],
                    &mut captured,
                )?;
            }
        }
        // Finish the current read even if it crosses the batch size. The demo
        // scans each batch for quit and keeps only a bounded display preview.
        while captured.len() < CAPTURE_BATCH_BYTES {
            let until = self
                .clipboard_capture
                .wait_until(&self.reply_tail, deadline)?;
            let count = if self.stream.read_ahead.is_empty() {
                let Some(count) = read_tty(self.tty.as_fd(), &mut bytes, until)? else {
                    break;
                };
                count
            } else {
                self.stream.take_read_ahead(&mut bytes)
            };
            if count == 0 {
                return Err(input_closed());
            }
            self.stream.utf8.advance(&bytes[..count]);
            let bytes = discard_paste(&mut self.discarded_paste, &bytes[..count]);
            self.clipboard_capture
                .append(&mut self.reply_tail, bytes, &mut captured)?;
            if Instant::now() >= deadline {
                break;
            }
        }
        self.clipboard_capture
            .wait_until(&self.reply_tail, deadline)?;
        self.clipboard_capture.expire_paste();
        self.clipboard_capture
            .flush_idle_input(&self.reply_tail, &mut captured);
        Ok(captured)
    }

    pub(super) fn retain_captured_tail(
        &mut self,
        bytes: &[u8],
    ) {
        self.unread.extend(bytes);
        let capture = std::mem::take(&mut self.clipboard_capture);
        let count = bytes.len() + capture.prefix.len();
        self.unread.extend(capture.prefix);
        self.unread.rotate_right(count);
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.resize_signal);
    }
}

#[derive(Default)]
struct ClipboardCapture {
    prefix: Vec<u8>,
    prefix_deadline: Option<Instant>,
    utf8: Utf8Boundary,
    paste: PasteFraming,
    paste_idle_until: Option<Instant>,
}

impl ClipboardCapture {
    fn can_release_prefix(
        &self,
        tail: &ReplyTail,
    ) -> bool {
        // After a cancelled query only a lone Escape is still treated as a
        // key at expiry. A longer header must expire as an incomplete reply.
        !tail.clipboard_reply_outstanding || self.prefix == b"\x1b"
    }

    fn wait_until(
        &self,
        tail: &ReplyTail,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let deadline = self
            .paste_idle_until
            .map_or(deadline, |until| deadline.min(until));
        if self.can_release_prefix(tail)
            && let Some(until) = self.prefix_deadline
        {
            return tail.wait_until(deadline.min(until));
        }
        tail.wait_until_with_clipboard_header(deadline, self.prefix_deadline)
    }

    fn flush_idle_input(
        &mut self,
        tail: &ReplyTail,
        captured: &mut Vec<u8>,
    ) {
        if self.can_release_prefix(tail)
            && self
                .prefix_deadline
                .is_some_and(|until| Instant::now() >= until)
        {
            captured.append(&mut self.prefix);
            self.prefix_deadline = None;
        }
    }

    fn hold_prefix(
        &mut self,
        expecting_clipboard: bool,
    ) {
        let timeout = if expecting_clipboard {
            clipboard_recovery_timeout(&self.prefix)
        } else {
            ESCAPE_DELAY
        };
        self.prefix_deadline = Some(Instant::now() + timeout);
    }

    fn expire_paste(&mut self) {
        if self
            .paste_idle_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.paste = PasteFraming::default();
            self.paste_idle_until = None;
        }
    }

    fn append(
        &mut self,
        tail: &mut ReplyTail,
        bytes: &[u8],
        captured: &mut Vec<u8>,
    ) -> io::Result<()> {
        self.wait_until(tail, Instant::now())?;
        self.expire_paste();
        for &byte in bytes {
            let continuation = self.utf8.continuation(byte);
            if tail.is_pending() {
                tail.discard(&[byte])?;
                continue;
            }
            let was_pasting = self.paste.active;
            self.paste.push(byte);
            if was_pasting || self.paste.active {
                self.paste_idle_until = self
                    .paste
                    .active
                    .then(|| Instant::now() + PASTE_IDLE_TIMEOUT);
                captured.push(byte);
                continue;
            }
            if !self.prefix.is_empty() {
                self.prefix.push(byte);
                if CLIPBOARD_REPLY_HEADERS.contains(&self.prefix.as_slice()) {
                    self.prefix.clear();
                    self.prefix_deadline = None;
                    tail.start(StringReplyKind::Clipboard, StringEnd::default());
                    continue;
                }
                if clipboard_header_prefix(&self.prefix) {
                    self.hold_prefix(tail.clipboard_reply_outstanding);
                    continue;
                }
                // The mismatching byte may itself start another header.
                self.prefix.pop();
                captured.append(&mut self.prefix);
                self.prefix_deadline = None;
            }
            if byte == 0x1b || (byte == 0x9d && !continuation) {
                self.prefix.push(byte);
                self.hold_prefix(tail.clipboard_reply_outstanding);
            } else {
                captured.push(byte);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct EventDecoder {
    prefix: Vec<u8>,
    interrupted_prefix: Vec<u8>,
    reply_tail: ReplyTail,
    escape_deadline: Option<Instant>,
    clipboard_prefix_deadline: Option<Instant>,
    discard_csi: bool,
    paste: Option<PendingPaste>,
}

impl EventDecoder {
    fn escape_wait_until(
        &mut self,
        deadline: Instant,
    ) -> Instant {
        if self.clipboard_prefix_deadline.is_none()
            && matches!(self.prefix.as_slice(), b"\x1b" | b"\x1b]" | b"\x1bP")
        {
            // The menu can time out and redraw while the escape is still
            // ambiguous.
            let escape_deadline = self
                .escape_deadline
                .get_or_insert_with(|| Instant::now() + ESCAPE_DELAY);
            deadline.min(*escape_deadline)
        } else {
            deadline
        }
    }

    fn recovery_deadline(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        if self.prefix == b"\x1b"
            && let Some(until) = self.clipboard_prefix_deadline
        {
            return self.reply_tail.wait_until(deadline.min(until));
        }
        self.reply_tail
            .wait_until_with_clipboard_header(deadline, self.clipboard_prefix_deadline)
    }

    fn paste_wait_until(
        &self,
        deadline: Instant,
    ) -> Instant {
        self.paste
            .as_ref()
            .map_or(deadline, |paste| deadline.min(paste.idle_until))
    }

    fn finish_escape(
        &mut self,
        wait_until: Instant,
    ) -> Option<Event> {
        // A lone Escape is still a key if the reply never arrives.
        let escape_deadline = if self.prefix == b"\x1b" {
            self.clipboard_prefix_deadline.or(self.escape_deadline)
        } else {
            self.escape_deadline
        };
        if escape_deadline.is_none_or(|until| wait_until < until) {
            return None;
        }
        let event = terminput::Event::parse_from(&self.prefix).ok().flatten();
        self.prefix.clear();
        self.interrupted_prefix.clear();
        self.escape_deadline = None;
        self.clipboard_prefix_deadline = None;
        terminput_crossterm::to_crossterm(event?).ok()
    }

    fn next_event(
        &mut self,
        unread: &mut VecDeque<u8>,
        clipboard_reply_outstanding: &mut bool,
    ) -> io::Result<Option<Event>> {
        if self
            .paste
            .as_ref()
            .is_some_and(|paste| Instant::now() >= paste.idle_until)
        {
            self.paste = None;
            self.prefix.clear();
        }
        while let Some(byte) = unread.pop_front() {
            self.escape_deadline = None;
            if let Some(paste) = &mut self.paste {
                paste.idle_until = Instant::now() + PASTE_IDLE_TIMEOUT;
                // Keep scanning for the end of an oversize paste so its text
                // cannot turn into menu commands.
                if self.prefix.len() < MAX_PASTE_FRAME_BYTES {
                    self.prefix.push(byte);
                }
                if let Some(len) = paste.end.push(byte, PASTE_END) {
                    self.prefix.truncate(self.prefix.len() - len);
                    self.paste = None;
                    if self.prefix.len() <= MAX_PASTE_BYTES {
                        let text = String::from_utf8_lossy(&self.prefix).into_owned();
                        self.prefix.clear();
                        return Ok(Some(Event::Paste(text)));
                    }
                    self.prefix.clear();
                }
                continue;
            }
            if self.reply_tail.is_pending() {
                self.reply_tail.discard(&[byte])?;
                if !self.reply_tail.is_pending() {
                    self.resume_interrupted_key();
                }
                continue;
            }
            if self.discard_csi {
                self.discard_csi = matches!(byte, 0x20..=0x3f);
                if byte != 0x1b && byte != 0x9b {
                    if !self.discard_csi {
                        self.resume_interrupted_key();
                    }
                    continue;
                }
            }
            let possible_string =
                self.prefix.starts_with(b"\x1bP") || self.prefix.starts_with(b"\x1b]");
            if byte == 0x9b {
                let text = self.prefix.strip_prefix(b"\x1b").unwrap_or(&self.prefix);
                if text
                    .first()
                    .is_some_and(|byte| (0xc0..=0xf7).contains(byte))
                {
                    let mut utf8 = Utf8Boundary::default();
                    utf8.advance(text);
                    if !utf8.continuation(byte) {
                        self.prefix.clear();
                    }
                }
            }
            if self.prefix.len() > 1
                && !possible_string
                && (byte == 0x1b
                    || (byte == 0x9b
                        && self.prefix.starts_with(b"\x1b[")
                        && !self.prefix.starts_with(b"\x1b[M")))
            {
                // A reply may begin in the middle of a split key. Keep the
                // old prefix until the new sequence is classified.
                if self.interrupted_prefix.is_empty() {
                    std::mem::swap(&mut self.interrupted_prefix, &mut self.prefix);
                } else {
                    self.prefix.clear();
                }
            }
            if self.prefix.is_empty() {
                let introducer: &[u8] = match byte {
                    0x90 => b"\x1bP",
                    0x9b => b"\x1b[",
                    0x9d => b"\x1b]",
                    _ => &[],
                };
                if !introducer.is_empty() {
                    self.prefix.extend_from_slice(introducer);
                    self.hold_clipboard_prefix(*clipboard_reply_outstanding);
                    continue;
                }
            }
            self.prefix.push(byte);
            if self.prefix == PASTE_START {
                self.prefix.clear();
                self.interrupted_prefix.clear();
                self.paste = Some(PendingPaste {
                    end: Default::default(),
                    idle_until: Instant::now() + PASTE_IDLE_TIMEOUT,
                });
                continue;
            }

            if let Some((kind, size)) = string_reply_header(&self.prefix, Utf8Boundary::default())
                && self.prefix.len() == size
            {
                if kind == StringReplyKind::Clipboard {
                    *clipboard_reply_outstanding = false;
                    self.clipboard_prefix_deadline = None;
                }
                self.reply_tail.start(kind, StringEnd::default());
                self.prefix.clear();
                continue;
            }
            if clipboard_header_prefix(&self.prefix) {
                self.hold_clipboard_prefix(*clipboard_reply_outstanding);
                continue;
            }
            self.clipboard_prefix_deadline = None;
            if dcs_header_prefix(&self.prefix) {
                continue;
            }
            // ESC P and ESC ] can also be Alt keys. Replay any bytes we
            // looked at while checking for a reply header.
            if possible_string {
                for byte in self.prefix.drain(2..).rev() {
                    unread.push_front(byte);
                }
            }
            if self.prefix.len() >= MAX_CSI_BYTES
                && self.prefix.starts_with(b"\x1b[")
                && matches!(byte, 0x20..=0x3f)
            {
                self.prefix.clear();
                self.discard_csi = true;
                continue;
            }
            let csi_boundary = at_csi_boundary(&self.prefix);
            let parsed = if csi_boundary
                && matches!(
                    plain_cursor_report(&self.prefix),
                    Some((CursorReportKind::Unambiguous, _))
                ) {
                Ok(None)
            } else {
                terminput::Event::parse_from(&self.prefix)
            };
            if matches!(parsed, Ok(None)) && !csi_boundary {
                continue;
            }
            let complete_csi = csi_boundary && matches!(self.prefix.last(), Some(0x40..=0x7e));
            self.prefix.clear();
            if let Ok(Some(event)) = parsed
                && let Ok(event) = terminput_crossterm::to_crossterm(event)
            {
                self.interrupted_prefix.clear();
                return Ok(Some(event));
            }
            if complete_csi {
                self.resume_interrupted_key();
            } else {
                self.interrupted_prefix.clear();
            }
        }
        Ok(None)
    }

    fn hold_clipboard_prefix(
        &mut self,
        reply_outstanding: bool,
    ) {
        // A permission prompt can outlast the query. Start the recovery
        // timeout when bytes arrive, even if the query ended long ago.
        if reply_outstanding && clipboard_header_prefix(&self.prefix) {
            self.clipboard_prefix_deadline =
                Some(Instant::now() + clipboard_recovery_timeout(&self.prefix));
        }
    }

    fn resume_interrupted_key(&mut self) {
        std::mem::swap(&mut self.prefix, &mut self.interrupted_prefix);
    }
}

fn clipboard_recovery_timeout(prefix: &[u8]) -> Duration {
    // A lone ESC can be an ordinary key. Give a split header more time than
    // a regular escape sequence without making every Escape wait two seconds.
    if prefix == b"\x1b" {
        CLIPBOARD_ESCAPE_DELAY
    } else {
        REPLY_RECOVERY_TIMEOUT
    }
}

fn at_csi_boundary(prefix: &[u8]) -> bool {
    if !prefix.starts_with(b"\x1b[") || prefix.len() == 2 {
        return false;
    }
    // X10 mouse has three data bytes after M. Linux console F1-F5
    // have another final byte after the second '['.
    if prefix.starts_with(b"\x1b[M") {
        return prefix.len() >= 6;
    }
    if prefix == b"\x1b[[" {
        return false;
    }
    // The event parser can return "need more" even after an unknown CSI
    // reaches its final byte, for example a private-mode report ending in $y.
    !matches!(prefix.last(), Some(0x20..=0x3f))
}

fn read_tty(
    fd: BorrowedFd<'_>,
    bytes: &mut [u8],
    deadline: Instant,
) -> io::Result<Option<usize>> {
    let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
    if poll_until(&mut fds, deadline)? {
        return read(fd, bytes).map(Some);
    }
    Ok(None)
}

fn read(
    fd: BorrowedFd<'_>,
    bytes: &mut [u8],
) -> io::Result<usize> {
    rustix::io::retry_on_intr(|| rustix::io::read(fd, &mut *bytes)).map_err(io::Error::other)
}

fn input_closed() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "terminal input closed")
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use crossterm::event::MouseEventKind;

    use super::super::CLIPBOARD_HEADER;
    use super::super::MAX_PROBE_BYTES;
    use super::super::Query;
    use super::*;

    fn input_pair() -> (UnixStream, Input) {
        let (terminal, tty) = UnixStream::pair().unwrap();
        (terminal, Input::from_tty(tty.into()).unwrap())
    }

    #[test]
    fn cursor_probe_preserves_shift_f3_for_the_menu() {
        for report in [b"\x1b[6;11R".as_slice(), b"\x9b6;11R"] {
            let (mut terminal, mut input) = input_pair();
            terminal.write_all(b"\x1b[1;2R").unwrap();
            terminal.write_all(report).unwrap();
            terminal.write_all(b"q").unwrap();
            let wait = Duration::from_secs(1);
            let reply = Query::CURSOR_POSITION.reply;

            assert_eq!(
                input.read_reply(&reply, Instant::now() + wait).unwrap(),
                report
            );
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Key(KeyEvent::new(
                    KeyCode::F(3),
                    KeyModifiers::SHIFT
                )))
            );
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Key(KeyCode::Char('q').into()))
            );
        }
    }

    #[test]
    fn probes_preserve_a_split_reply_and_reuse_unclassified_read_ahead() {
        let (mut terminal, mut input) = input_pair();
        let mut bytes = b"cRycR".repeat(51);
        bytes.extend(b"\x1b[?63;4;7c\x1b[6;11R\x1b[");
        terminal.write_all(&bytes).unwrap();
        let wait = Duration::from_secs(1);
        assert_eq!(
            input
                .read_reply(&Reply::Da1, Instant::now() + wait)
                .unwrap(),
            b"\x1b[?63;4;7c"
        );
        assert_eq!(
            input
                .read_reply(&Reply::CursorPosition, Instant::now() + wait)
                .unwrap(),
            b"\x1b[6;11R"
        );
        assert_eq!(input.unread, &bytes[..255]);
        input.unread.clear();
        terminal.write_all(b"D").unwrap();
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Left.into()))
        );
    }

    #[test]
    fn menu_poll_expiration_preserves_a_split_arrow_key() {
        let (mut terminal, mut input) = input_pair();

        terminal.write_all(b"\x1b").unwrap();
        assert_eq!(input.poll_event(Duration::ZERO).unwrap(), None);
        terminal.write_all(b"[A").unwrap();
        assert_eq!(
            input.poll_event(Duration::from_secs(1)).unwrap(),
            Some(Event::Key(KeyCode::Up.into()))
        );
    }

    #[test]
    fn escape_and_alt_right_bracket_are_available_without_a_clipboard_expectation() {
        let mut decoder = EventDecoder::default();
        for (bytes, key) in [
            (b"\x1b".as_slice(), KeyCode::Esc.into()),
            (
                b"\x1b]",
                KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT),
            ),
        ] {
            let mut unread = VecDeque::from(bytes.to_vec());
            assert!(
                decoder
                    .next_event(&mut unread, &mut false)
                    .unwrap()
                    .is_none()
            );
            let now = Instant::now();
            let until = decoder.escape_wait_until(now + Duration::from_secs(1));
            assert_eq!(decoder.finish_escape(now), None);
            assert_eq!(decoder.finish_escape(until), Some(Event::Key(key)));
        }
    }

    #[test]
    fn every_strict_clipboard_header_prefix_is_held_during_recovery() {
        let mut decoder = EventDecoder::default();
        let mut reply_outstanding = true;
        for &byte in &CLIPBOARD_HEADER[..CLIPBOARD_HEADER.len() - 1] {
            let mut unread = VecDeque::from([byte]);
            assert!(
                decoder
                    .next_event(&mut unread, &mut reply_outstanding)
                    .unwrap()
                    .is_none()
            );
            assert!(decoder.clipboard_prefix_deadline.is_some());
            assert!(decoder.finish_escape(Instant::now()).is_none());
        }
    }

    #[test]
    fn timed_out_clipboard_query_discards_a_split_reply_before_polling_keys() {
        for prefix_read_by_query in [false, true] {
            let (mut terminal, mut input) = input_pair();
            if prefix_read_by_query {
                terminal.write_all(b"\x1b").unwrap();
            }
            assert!(
                input
                    .read_reply(&Reply::Osc52, Instant::now() + Duration::from_millis(50))
                    .unwrap()
                    .is_empty()
            );
            if !prefix_read_by_query {
                terminal.write_all(b"\x1b").unwrap();
            }
            assert_eq!(input.poll_event(ESCAPE_DELAY * 2).unwrap(), None);

            terminal.write_all(b"]52;c;cQ==\x07j").unwrap();
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char('j').into()))
            );
        }
    }

    #[test]
    fn menu_filters_a_split_reply_long_after_clipboard_query_cancellation() {
        let (mut terminal, mut input) = input_pair();
        terminal.write_all(b"\x03").unwrap();
        let wait = Duration::from_secs(1);
        assert!(
            input
                .read_reply(&Reply::Osc52, Instant::now() + wait)
                .unwrap()
                .is_empty()
        );

        std::thread::sleep(REPLY_RECOVERY_TIMEOUT);
        terminal
            .write_all(b"\x1b[200~\x1b]52;c;pasted\x07\x1b[201~\x1b")
            .unwrap();
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Paste("\x1b]52;c;pasted\x07".to_owned()))
        );
        assert_eq!(input.poll_event(ESCAPE_DELAY * 2).unwrap(), None);

        terminal.write_all(b"]52;c;late\x07j").unwrap();
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Char('j').into()))
        );
        assert!(!input.reply_tail.clipboard_reply_outstanding);

        terminal.write_all(b"\x1b").unwrap();
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Esc.into()))
        );
    }

    #[test]
    fn unanswered_clipboard_query_does_not_delay_escape_until_recovery_timeout() {
        let (mut terminal, mut input) = input_pair();
        let wait = Duration::from_secs(1);
        terminal.write_all(b"\x03").unwrap();
        assert!(
            input
                .read_reply(&Reply::Osc52, Instant::now() + wait)
                .unwrap()
                .is_empty()
        );

        for _ in 0..2 {
            terminal.write_all(b"\x1b").unwrap();
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Key(KeyCode::Esc.into()))
            );
        }
        assert!(input.reply_tail.clipboard_reply_outstanding);
    }

    #[test]
    fn reply_preserves_navigation_mouse_and_paste_in_order() {
        let (mut terminal, input) = UnixStream::pair().unwrap();
        let mut unread = VecDeque::from([0xc3]);
        let mut stream = TtyStream::default();
        stream.utf8.advance(b"\xc3");
        terminal
            .write_all(b"\xa9\x1b[1;5A\x1b[<64;3;2M\x1b[200~q\x1b[201~\x1b[?63;4;7c")
            .unwrap();
        let reply = read_terminal_reply_from_fd(
            input.as_fd(),
            &Reply::Da1,
            Instant::now() + Duration::from_secs(1),
            &mut unread,
            &mut ReplyTail::default(),
            &mut stream,
            &mut None,
        )
        .unwrap();
        assert_eq!(reply, b"\x1b[?63;4;7c");

        let mut decoder = EventDecoder::default();
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Key(KeyCode::Char('\u{00e9}').into()))
        );
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Key(KeyEvent::new(
                KeyCode::Up,
                KeyModifiers::CONTROL
            )))
        );
        assert!(
            matches!(decoder.next_event(&mut unread, &mut false).unwrap(), Some(Event::Mouse(mouse)) if mouse.kind == MouseEventKind::ScrollUp && mouse.column == 2 && mouse.row == 1)
        );
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Paste(String::from("q")))
        );
        assert!(unread.is_empty());
        assert!(decoder.prefix.is_empty());
    }

    #[test]
    fn bracketed_paste_accepts_both_csi_forms_without_mistaking_utf8_for_c1() {
        for start in [b"\x1b[200~".as_slice(), b"\x9b200~"] {
            for end in [b"\x1b[201~".as_slice(), b"\x9b201~"] {
                let payload = b"q\xc3\x9b201~\xe2\x80\x9b201~\xf0\x9f\xa0\x9b201~\x1bP1$sq\x1b\\";
                let mut decoder = EventDecoder::default();
                let frame = [start, payload, end].concat();
                let mut unread = VecDeque::new();
                for &byte in &frame[..frame.len() - 1] {
                    unread.push_back(byte);
                    assert_eq!(decoder.next_event(&mut unread, &mut false).unwrap(), None);
                }
                unread.extend(b"~q");
                assert_eq!(
                    decoder.next_event(&mut unread, &mut false).unwrap(),
                    Some(Event::Paste(String::from_utf8_lossy(payload).into_owned()))
                );
                assert_eq!(
                    decoder.next_event(&mut unread, &mut false).unwrap(),
                    Some(Event::Key(KeyCode::Char('q').into()))
                );
            }
        }
    }

    #[test]
    fn c1_paste_delimiters_after_invalid_utf8_leads_are_still_controls() {
        for lead in [0xc0, 0xe0, 0xf4, 0xf5] {
            let mut decoder = EventDecoder::default();
            let mut unread = VecDeque::from([lead]);
            unread.extend(b"\x9b200~");
            unread.push_back(lead);
            unread.extend(b"\x9b201~");
            assert_eq!(
                decoder.next_event(&mut unread, &mut false).unwrap(),
                Some(Event::Paste(String::from("\u{fffd}")))
            );
        }
    }

    #[test]
    fn an_oversize_paste_does_not_emit_text_or_consume_the_next_key() {
        for end in [b"\x1b[201~".as_slice(), b"\x9b201~"] {
            let mut decoder = EventDecoder::default();
            let mut unread = VecDeque::from(PASTE_START.to_vec());
            unread.extend(std::iter::repeat_n(b'q', MAX_PASTE_FRAME_BYTES + 1));
            assert_eq!(decoder.next_event(&mut unread, &mut false).unwrap(), None);
            assert_eq!(decoder.prefix.len(), MAX_PASTE_FRAME_BYTES);

            unread.extend(end);
            unread.push_back(b'j');
            assert_eq!(
                decoder.next_event(&mut unread, &mut false).unwrap(),
                Some(Event::Key(KeyCode::Char('j').into()))
            );
        }
    }

    #[test]
    fn an_idle_paste_is_abandoned_before_decoding_the_next_key() {
        let mut decoder = EventDecoder::default();
        let mut unread = VecDeque::from(b"\x1b[200~q\x1b[20".to_vec());
        assert_eq!(decoder.next_event(&mut unread, &mut false).unwrap(), None);
        decoder.paste.as_mut().unwrap().idle_until = Instant::now();

        unread.push_back(b'j');
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Key(KeyCode::Char('j').into()))
        );
    }

    #[test]
    fn da1_probe_retains_pasted_replies_as_input() {
        for (start, end) in [
            (PASTE_START, PASTE_END),
            (b"\x9b200~".as_slice(), b"\x9b201~".as_slice()),
        ] {
            let (mut terminal, mut input) = input_pair();
            let text = "\u{1b}[?64;4c\u{1b}]52;c;eA==\u{7}\u{db}201~";
            let response = b"\x1b[?65;9c";
            for bytes in [b"a", start, text.as_bytes(), end, response, b"q"] {
                terminal.write_all(bytes).unwrap();
            }

            let wait = Duration::from_secs(1);
            assert_eq!(
                input
                    .read_reply(&Reply::Da1, Instant::now() + wait)
                    .unwrap(),
                response
            );
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Key(KeyCode::Char('a').into()))
            );
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Paste(text.to_owned()))
            );
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Key(KeyCode::Char('q').into()))
            );
        }
    }

    #[test]
    fn da1_probe_resumes_a_paste_left_by_an_earlier_probe() {
        let (mut terminal, mut input) = input_pair();
        terminal.write_all(b"\x1b[200~start").unwrap();
        let reply = input
            .read_reply(&Reply::Da1, Instant::now() + Duration::from_millis(50))
            .unwrap();
        assert!(reply.is_empty());

        let wait = Duration::from_secs(1);
        terminal
            .write_all(b"\x1b[?64;4c\x1b[201~\x1b[?65;9c")
            .unwrap();
        assert_eq!(
            input
                .read_reply(&Reply::Da1, Instant::now() + wait)
                .unwrap(),
            b"\x1b[?65;9c"
        );
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Paste("start\u{1b}[?64;4c".to_owned()))
        );
    }

    fn buffer_paste_near_probe_limit(
        input: &mut Input,
        prefix: &[u8],
    ) {
        // Resume a buffered paste and cross the probe limit with two live
        // bytes, without relying on the socket buffer to fit the whole paste.
        input.unread.extend(prefix);
        input.unread.resize(MAX_PROBE_BYTES - 1, b'x');
    }

    #[test]
    fn a_probe_drops_oversize_paste_and_drains_its_tail_after_timeout() {
        let (mut terminal, mut input) = input_pair();
        buffer_paste_near_probe_limit(&mut input, b"q\x1b[200~");
        terminal.write_all(b"xx\x1b[20").unwrap();

        assert!(
            input
                .read_reply(&Reply::Da1, Instant::now() + Duration::from_millis(250))
                .unwrap()
                .is_empty()
        );
        assert_eq!(input.unread, [b'q']);
        assert!(input.discarded_paste.is_some());

        terminal.write_all(b"1~j").unwrap();
        for byte in ['q', 'j'] {
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char(byte).into()))
            );
        }
        assert!(input.discarded_paste.is_none());
    }

    #[test]
    fn a_probe_drops_unterminated_oversize_paste_and_accepts_keys_after_idle() {
        let (mut terminal, mut input) = input_pair();
        buffer_paste_near_probe_limit(&mut input, PASTE_START);
        terminal.write_all(b"xx").unwrap();
        let wait = Duration::from_secs(1);
        assert!(
            input
                .read_reply(&Reply::Da1, Instant::now() + Duration::from_millis(250))
                .unwrap()
                .is_empty()
        );
        assert!(input.unread.is_empty());
        input.discarded_paste.as_mut().unwrap().idle_until = Instant::now();

        terminal.write_all(b"j").unwrap();
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Char('j').into()))
        );
        assert!(input.discarded_paste.is_none());
    }

    #[test]
    fn clipboard_probe_skips_fake_reply_and_cancel_in_oversize_paste() {
        let (mut terminal, mut input) = input_pair();
        buffer_paste_near_probe_limit(&mut input, b"q\x9b200~");
        terminal
            .write_all(b"xx\x03\x1b]52;c;fake\x07\x9b201~\x1b]52;c;eA==\x07j")
            .unwrap();
        let wait = Duration::from_secs(1);
        assert_eq!(
            input
                .read_reply(&Reply::Osc52, Instant::now() + wait)
                .unwrap(),
            b"\x1b]52;c;eA==\x07"
        );
        assert_eq!(input.unread, [b'q']);
        for byte in ['q', 'j'] {
            assert_eq!(
                input.poll_event(wait).unwrap(),
                Some(Event::Key(KeyCode::Char(byte).into()))
            );
        }
    }

    #[test]
    fn clipboard_probe_recovers_from_an_unterminated_paste_after_idle() {
        let reply = b"\x9d52;c;eA==\x07";
        for (next_input, expected) in [
            (reply.as_slice(), reply.as_slice()),
            (b"\x03".as_slice(), b"".as_slice()),
        ] {
            let (mut terminal, mut input) = input_pair();
            terminal
                .write_all(b"q\x1b[200~\x03\x1b]52;c;fake\x07\xc3")
                .unwrap();

            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(PASTE_IDLE_TIMEOUT + Duration::from_millis(250));
                    terminal.write_all(next_input).unwrap();
                    terminal.write_all(b"j").unwrap();
                });
                assert_eq!(
                    input
                        .read_reply(&Reply::Osc52, Instant::now() + Duration::from_secs(3))
                        .unwrap(),
                    expected
                );
            });
            assert_eq!(input.unread, [b'q']);
            assert_eq!(
                input.reply_tail.clipboard_reply_outstanding,
                expected.is_empty()
            );
            for byte in ['q', 'j'] {
                assert_eq!(
                    input.poll_event(Duration::from_secs(1)).unwrap(),
                    Some(Event::Key(KeyCode::Char(byte).into()))
                );
            }
        }
    }

    #[test]
    fn buffered_ctrl_c_cancels_a_clipboard_query_outside_paste() {
        let (mut terminal, mut input) = input_pair();
        terminal
            .write_all(b"\r\x1b[200~\x03\x1b[201~\x03\x1b[A")
            .unwrap();
        let wait = Duration::from_secs(1);
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Enter.into()))
        );
        assert!(input.unread.contains(&3));
        assert!(
            input
                .read_reply(&Reply::Osc52, Instant::now())
                .unwrap()
                .is_empty()
        );
        assert!(input.reply_tail.clipboard_reply_outstanding);
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Paste("\x03".to_owned()))
        );
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Up.into()))
        );
    }

    #[test]
    fn raw_capture_filters_split_clipboard_replies_and_preserves_ordinary_input() {
        for header in CLIPBOARD_REPLY_HEADERS {
            for clipboard_reply_outstanding in [false, true] {
                let mut capture = ClipboardCapture::default();
                let mut tail = ReplyTail {
                    clipboard_reply_outstanding,
                    ..ReplyTail::default()
                };
                let mut captured = Vec::new();
                capture
                    .append(&mut tail, b"\x1b[A\xc3\x9d52;", &mut captured)
                    .unwrap();
                for &byte in *header {
                    capture.append(&mut tail, &[byte], &mut captured).unwrap();
                    assert_eq!(captured, b"\x1b[A\xc3\x9d52;");
                }
                capture
                    .append(&mut tail, b"c;qqqq\x1b", &mut captured)
                    .unwrap();
                assert_eq!(captured, b"\x1b[A\xc3\x9d52;");
                capture
                    .append(&mut tail, b"\\\x1b[O", &mut captured)
                    .unwrap();
                assert_eq!(captured, b"\x1b[A\xc3\x9d52;\x1b[O");
            }
        }
    }

    #[test]
    fn raw_capture_returns_post_quit_bytes_before_uncaptured_read_ahead() {
        let (_terminal, mut input) = input_pair();
        input.unread.resize(CAPTURE_BATCH_BYTES - 2, b'x');
        input.unread.extend(b"qjk");

        let bytes = input
            .capture_bytes(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(&bytes[CAPTURE_BATCH_BYTES - 2..], b"qj");
        input.retain_captured_tail(&bytes[CAPTURE_BATCH_BYTES - 1..]);
        for expected in ['j', 'k'] {
            assert_eq!(
                input.poll_event(Duration::ZERO).unwrap(),
                Some(Event::Key(KeyCode::Char(expected).into()))
            );
        }
    }

    #[test]
    fn raw_capture_holds_partial_clipboard_headers_after_query_cancellation() {
        for header in CLIPBOARD_REPLY_HEADERS {
            for split in 1..header.len() {
                let (prefix, rest) = header.split_at(split);
                let (mut terminal, mut input) = input_pair();
                terminal.write_all(b"\x03").unwrap();
                assert!(
                    input
                        .read_reply(&Reply::Osc52, Instant::now() + Duration::from_secs(1))
                        .unwrap()
                        .is_empty()
                );
                terminal.write_all(prefix).unwrap();
                let captured = input
                    .capture_bytes(Instant::now() + ESCAPE_DELAY * 2)
                    .unwrap();
                assert!(captured.is_empty(), "partial header leaked: {captured:?}");

                terminal.write_all(rest).unwrap();
                terminal.write_all(b"c;qqqq\x07\x1b[I").unwrap();
                let captured = input
                    .capture_bytes(Instant::now() + ESCAPE_DELAY * 2)
                    .unwrap();
                assert_eq!(captured, b"\x1b[I");
            }
        }
    }

    #[test]
    fn raw_capture_preserves_complete_and_incomplete_clipboard_bytes_in_paste() {
        for start in [PASTE_START, b"\x9b200~"] {
            for end in [PASTE_END, b"\x9b201~"] {
                let bytes = [start, b"\x1b]52;c;qqqq\x07\x9d52;c:q\x1b]52", end].concat();
                let mut capture = ClipboardCapture::default();
                let mut tail = ReplyTail::default();
                let mut captured = Vec::new();
                for &byte in &bytes {
                    capture.append(&mut tail, &[byte], &mut captured).unwrap();
                    assert!(!tail.is_pending());
                    assert!(capture.prefix_deadline.is_none() || captured.is_empty());
                }
                assert_eq!(captured, bytes);
                assert!(!capture.paste.active);

                capture
                    .append(&mut tail, b"\x1b]52;c;late\x07q", &mut captured)
                    .unwrap();
                assert_eq!(&captured[bytes.len()..], b"q");
            }
        }
    }

    #[test]
    fn raw_capture_releases_an_idle_escape_without_a_clipboard_expectation() {
        let mut capture = ClipboardCapture::default();
        let mut tail = ReplyTail::default();
        let mut captured = Vec::new();
        capture.append(&mut tail, b"\x1b", &mut captured).unwrap();
        assert!(captured.is_empty());
        assert!(capture.prefix_deadline.is_some());

        capture.prefix_deadline = Some(Instant::now());
        capture.flush_idle_input(&tail, &mut captured);
        assert_eq!(captured, b"\x1b");
    }

    #[test]
    fn raw_capture_displays_idle_partial_osc_without_a_clipboard_query() {
        let (mut terminal, mut input) = input_pair();
        for prefix in [b"\x1b]".as_slice(), b"\x1b]5", b"\x1b]52", b"\x9d52"] {
            terminal.write_all(prefix).unwrap();
            let deadline = Instant::now() + ESCAPE_DELAY * 4;
            assert_eq!(input.capture_bytes(deadline).unwrap(), prefix);
        }

        terminal.write_all(b"q").unwrap();
        let deadline = Instant::now() + ESCAPE_DELAY * 4;
        assert_eq!(input.capture_bytes(deadline).unwrap(), b"q");
    }

    #[test]
    fn decoder_discards_unmatched_replies_and_recovers_after_an_overlong_csi() {
        let mut unread =
            VecDeque::from(b"\x1b[?1;2$y\x9b?3;2$y\x1b[6;11R\x1bP1$sq\x1b\\\x1b[?".to_vec());
        unread.extend(std::iter::repeat_n(b'1', 2 * MAX_CSI_BYTES));
        unread.extend(b"j\x1b[");
        let mut decoder = EventDecoder::default();
        assert!(
            decoder
                .next_event(&mut unread, &mut false)
                .unwrap()
                .is_none()
        );
        assert_eq!(decoder.prefix, b"\x1b[");

        unread.extend(b"\x1b[?25;2$yF\x1b[1;5Rq");
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Key(KeyCode::End.into()))
        );
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Key(KeyEvent::new(
                KeyCode::F(3),
                KeyModifiers::CONTROL
            )))
        );
        assert_eq!(
            decoder.next_event(&mut unread, &mut false).unwrap(),
            Some(Event::Key(KeyCode::Char('q').into()))
        );
    }
}

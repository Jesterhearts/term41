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

use super::paste::PASTE_END;
use super::paste::PASTE_IDLE_TIMEOUT;
use super::paste::PASTE_START;
use super::paste::PasteFraming;
use super::paste::PendingPaste;
use super::paste::discard_paste;
use super::reply::CLIPBOARD_REPLY_HEADERS;
use super::reply::CsiReplyScan;
use super::reply::CursorReportKind;
use super::reply::REPLY_RECOVERY_TIMEOUT;
use super::reply::Reply;
use super::reply::ReplyTail;
use super::reply::StringEnd;
use super::reply::StringReplyFrame;
use super::reply::StringReplyKind;
use super::reply::clipboard_header_prefix;
use super::reply::clipboard_header_wait_until;
use super::reply::dcs_header_prefix;
use super::reply::plain_cursor_report;
use super::reply::string_reply_header;
use crate::reply_bytes::Utf8Boundary;
use crate::termination;
use crate::termination::poll_until;

// Cap retained input across the whole probe, including pasted bytes.
// The menu has its own, larger limit for pastes read outside a probe.
const MAX_PROBE_BYTES: usize = 64 * 1024;

const ESCAPE_DELAY: Duration = Duration::from_millis(25);
const CLIPBOARD_ESCAPE_DELAY: Duration = Duration::from_millis(250);
const MAX_CSI_BYTES: usize = 1024;
const MAX_PASTE_BYTES: usize = 1024 * 1024;
// Leave room for the longest terminator and one byte to detect overflow.
const MAX_PASTE_FRAME_BYTES: usize = MAX_PASTE_BYTES + b"\x1b[201~".len() + 1;
pub(super) const CAPTURE_BATCH_BYTES: usize = 4096;

#[derive(Default)]
struct TtyStream {
    // Bytes read beyond a reply boundary still need their original framing.
    read_ahead: VecDeque<u8>,
    utf8: Utf8Boundary,
}

impl TtyStream {
    fn fill_probe_buffer(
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
    clipboard_reply_outstanding: bool,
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
            clipboard_reply_outstanding: false,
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
            if let Some(event) = self
                .decoder
                .next_event(&mut self.unread, &mut self.clipboard_reply_outstanding)?
            {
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
        read_terminal_reply_from_fd(self, reply, deadline)
    }

    pub(super) fn capture_bytes(
        &mut self,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        // Each raw demo starts after a complete menu event. If a resize or
        // timeout preceded the transition, any prefix still comes first.
        self.decoder.retain_key_prefix(&mut self.unread);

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
                    &mut self.clipboard_reply_outstanding,
                    &bytes[..count],
                    &mut captured,
                )?;
            }
        }
        // Finish the current read even if it crosses the batch size. The demo
        // scans each batch for quit and keeps only a bounded display preview.
        while captured.len() < CAPTURE_BATCH_BYTES {
            let until = self.clipboard_capture.wait_until(
                &self.reply_tail,
                self.clipboard_reply_outstanding,
                deadline,
            )?;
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
            self.clipboard_capture.append(
                &mut self.reply_tail,
                &mut self.clipboard_reply_outstanding,
                bytes,
                &mut captured,
            )?;
            if Instant::now() >= deadline {
                break;
            }
        }
        self.clipboard_capture.wait_until(
            &self.reply_tail,
            self.clipboard_reply_outstanding,
            deadline,
        )?;
        self.clipboard_capture.expire_paste();
        self.clipboard_capture
            .flush_idle_input(self.clipboard_reply_outstanding, &mut captured);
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

fn read_terminal_reply_from_fd(
    input: &mut Input,
    reply: &Reply,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    let fd = input.tty.as_fd();
    let Input {
        unread,
        reply_tail,
        clipboard_reply_outstanding,
        stream,
        discarded_paste,
        ..
    } = input;
    let mut bytes = Vec::new();
    let mut ambiguous_cursor_report = None;
    let mut frame = None::<StringReplyFrame>;
    let mut utf8 = stream.utf8;
    let mut csi = CsiReplyScan::default();
    // A prior probe or a menu read may have buffered the start of a paste.
    let mut paste = PasteFraming::default();
    let mut paste_start = None;
    for (index, &byte) in unread.iter().enumerate() {
        if matches!(reply, Reply::Osc52) && !paste.active && byte == 3 {
            unread.remove(index);
            *clipboard_reply_outstanding = true;
            return Ok(Vec::new());
        }
        if let Some(len) = paste.push(byte) {
            paste_start = paste.active.then_some(index + 1 - len);
        }
    }
    paste.delimiter.utf8 = stream.utf8;
    let mut paste_idle_until = Instant::now() + PASTE_IDLE_TIMEOUT;
    while Instant::now() < deadline
        && (paste.active
            || discarded_paste.is_some()
            || unread.len() + bytes.len() < MAX_PROBE_BYTES)
    {
        let mut wait_until = reply_tail.wait_until(deadline)?;
        if paste.active {
            wait_until = wait_until.min(paste_idle_until);
        }
        if stream.read_ahead.is_empty() {
            match stream.fill_probe_buffer(fd, wait_until)? {
                Some(count) if count > 0 => {}
                None if paste.active && wait_until == paste_idle_until => {
                    // Drop the unfinished frame before looking for fresh
                    // input.
                    unread.truncate(paste_start.take().unwrap());
                    paste = PasteFraming::default();
                    stream.utf8 = Utf8Boundary::default();
                    utf8 = stream.utf8;
                    continue;
                }
                _ => break,
            }
        }
        let byte = stream.read_ahead.pop_front().unwrap();
        let continuation = stream.utf8.continuation(byte);
        let input = reply_tail.discard(std::slice::from_ref(&byte))?;
        if discard_paste(discarded_paste, input).is_empty() {
            // The next input byte starts at the live stream boundary, not
            // after any partial key kept in unread while discarding the
            // reply.
            utf8 = stream.utf8;
            paste.delimiter.utf8 = stream.utf8;
            csi = CsiReplyScan::default();
            continue;
        }
        if frame.is_none() {
            let was_pasting = paste.active;
            let delimiter = paste.push(byte);
            if was_pasting || paste.active {
                paste_idle_until = Instant::now() + PASTE_IDLE_TIMEOUT;
                if !was_pasting {
                    unread.extend(bytes.drain(..));
                    paste_start = Some(unread.len() + 1 - delimiter.unwrap());
                }
                if unread.len() < MAX_PROBE_BYTES {
                    unread.push_back(byte);
                } else {
                    // Drop the entire paste and continue scanning its end
                    // even if this query returns before the paste finishes.
                    unread.truncate(paste_start.take().unwrap());
                    if paste.active {
                        *discarded_paste = Some(PendingPaste {
                            end: std::mem::take(&mut paste.delimiter),
                            idle_until: paste_idle_until,
                        });
                        paste.active = false;
                    }
                }
                utf8 = stream.utf8;
                csi = CsiReplyScan::default();
                continue;
            }
        }
        if matches!(reply, Reply::Osc52) && byte == 3 {
            if let Some(frame) = frame {
                reply_tail.drain_frame(frame);
            } else {
                *clipboard_reply_outstanding = true;
            }
            unread.extend(bytes);
            return Ok(Vec::new());
        }
        if let Some(current) = &mut frame {
            if current.push(byte) {
                return frame.take().unwrap().finish();
            }
            continue;
        }
        bytes.push(byte);
        if let Some((kind, len)) = string_reply_header(&bytes, utf8) {
            let header = bytes.split_off(bytes.len() - len);
            unread.extend(bytes.drain(..));
            utf8 = stream.utf8;
            csi = CsiReplyScan::default();
            paste = PasteFraming::default();
            if kind == StringReplyKind::Clipboard {
                *clipboard_reply_outstanding = false;
            }
            frame = reply_tail.begin_frame(reply, kind, header);
            continue;
        }
        if let Some(range) = csi.push(reply, &bytes, continuation) {
            if matches!(reply, Reply::CursorPosition)
                && matches!(
                    plain_cursor_report(&bytes[range.clone()]),
                    Some((CursorReportKind::Ambiguous, _))
                )
            {
                // Keep the bytes in input order while waiting for a report
                // that cannot be a key. A real row-one report can still be
                // returned if no better match arrives.
                ambiguous_cursor_report =
                    Some(unread.len() + range.start..unread.len() + range.end);
                unread.extend(bytes.drain(..range.end));
                utf8 = stream.utf8;
                continue;
            }
            unread.extend(&bytes[..range.start]);
            return Ok(bytes[range].to_vec());
        }
    }
    let unanswered = frame.is_none() && matches!(reply, Reply::Osc52);
    reply_tail.finish_read(deadline, frame)?;
    if unanswered {
        *clipboard_reply_outstanding = true;
    }
    unread.extend(bytes);
    Ok(ambiguous_cursor_report.map_or_else(Vec::new, |range| unread.drain(range).collect()))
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
        reply_outstanding: bool,
    ) -> bool {
        // After a cancelled query only a lone Escape is still treated as a
        // key at expiry. A longer header must expire as an incomplete reply.
        !reply_outstanding || self.prefix == b"\x1b"
    }

    fn wait_until(
        &self,
        tail: &ReplyTail,
        reply_outstanding: bool,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let deadline = self
            .paste_idle_until
            .map_or(deadline, |until| deadline.min(until));
        if self.can_release_prefix(reply_outstanding)
            && let Some(until) = self.prefix_deadline
        {
            return tail.wait_until(deadline.min(until));
        }
        tail.wait_until_with_clipboard_header(deadline, self.prefix_deadline)
    }

    fn flush_idle_input(
        &mut self,
        reply_outstanding: bool,
        captured: &mut Vec<u8>,
    ) {
        if self.can_release_prefix(reply_outstanding)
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
        reply_outstanding: &mut bool,
        bytes: &[u8],
        captured: &mut Vec<u8>,
    ) -> io::Result<()> {
        self.wait_until(tail, *reply_outstanding, Instant::now())?;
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
                    *reply_outstanding = false;
                    tail.start(StringReplyKind::Clipboard, StringEnd::default());
                    continue;
                }
                if clipboard_header_prefix(&self.prefix) {
                    self.hold_prefix(*reply_outstanding);
                    continue;
                }
                // The mismatching byte may itself start another header.
                self.prefix.pop();
                captured.append(&mut self.prefix);
                self.prefix_deadline = None;
            }
            if byte == 0x1b || (byte == 0x9d && !continuation) {
                self.prefix.push(byte);
                self.hold_prefix(*reply_outstanding);
            } else {
                captured.push(byte);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct EventDecoder {
    mode: DecoderMode,
    interrupted_prefix: Vec<u8>,
}

enum DecoderMode {
    Key(KeyPrefix),
    Paste { frame: PendingPaste, bytes: Vec<u8> },
    Reply(ReplyTail),
    DiscardCsi,
}

impl Default for DecoderMode {
    fn default() -> Self {
        Self::Key(KeyPrefix::default())
    }
}

#[derive(Default)]
struct KeyPrefix {
    bytes: Vec<u8>,
    timing: KeyPrefixTiming,
}

#[derive(Clone, Copy, Default)]
enum KeyPrefixTiming {
    #[default]
    None,
    Escape(Instant),
    Clipboard(Instant),
}

impl KeyPrefix {
    fn hold_clipboard_prefix(
        &mut self,
        reply_outstanding: bool,
    ) {
        // Permission prompts can outlast the query. Start the recovery window
        // when reply bytes arrive.
        if reply_outstanding && clipboard_header_prefix(&self.bytes) {
            self.timing = KeyPrefixTiming::Clipboard(
                Instant::now() + clipboard_recovery_timeout(&self.bytes),
            );
        }
    }
}

impl EventDecoder {
    fn retain_key_prefix(
        &mut self,
        unread: &mut VecDeque<u8>,
    ) {
        if let DecoderMode::Key(key) = &mut self.mode {
            for byte in std::mem::take(key).bytes.into_iter().rev() {
                unread.push_front(byte);
            }
        }
    }

    fn escape_wait_until(
        &mut self,
        deadline: Instant,
    ) -> Instant {
        let DecoderMode::Key(key) = &mut self.mode else {
            return deadline;
        };
        if matches!(key.timing, KeyPrefixTiming::Clipboard(_))
            || !matches!(key.bytes.as_slice(), b"\x1b" | b"\x1b]" | b"\x1bP")
        {
            return deadline;
        }
        // Keep the escape deadline across redraws while the key is ambiguous.
        let until = match key.timing {
            KeyPrefixTiming::Escape(until) => until,
            _ => Instant::now() + ESCAPE_DELAY,
        };
        key.timing = KeyPrefixTiming::Escape(until);
        deadline.min(until)
    }

    fn recovery_deadline(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        match &self.mode {
            DecoderMode::Reply(tail) => tail.wait_until(deadline),
            DecoderMode::Key(KeyPrefix {
                bytes,
                timing: KeyPrefixTiming::Clipboard(until),
            }) => {
                if bytes == b"\x1b" {
                    // A lone Escape can still be an ordinary key.
                    Ok(deadline.min(*until))
                } else {
                    clipboard_header_wait_until(deadline, *until)
                }
            }
            _ => Ok(deadline),
        }
    }

    fn paste_wait_until(
        &self,
        deadline: Instant,
    ) -> Instant {
        match &self.mode {
            DecoderMode::Paste { frame, .. } => deadline.min(frame.idle_until),
            _ => deadline,
        }
    }

    fn finish_escape(
        &mut self,
        wait_until: Instant,
    ) -> Option<Event> {
        let DecoderMode::Key(key) = &mut self.mode else {
            return None;
        };
        let until = match key.timing {
            KeyPrefixTiming::Escape(until) => until,
            KeyPrefixTiming::Clipboard(until) if key.bytes == b"\x1b" => until,
            _ => return None,
        };
        if wait_until < until {
            return None;
        }
        let event = terminput::Event::parse_from(&key.bytes).ok().flatten();
        *key = KeyPrefix::default();
        self.interrupted_prefix.clear();
        terminput_crossterm::to_crossterm(event?).ok()
    }

    fn next_event(
        &mut self,
        unread: &mut VecDeque<u8>,
        clipboard_reply_outstanding: &mut bool,
    ) -> io::Result<Option<Event>> {
        if matches!(&self.mode, DecoderMode::Paste { frame, .. } if Instant::now() >= frame.idle_until)
        {
            self.mode = DecoderMode::default();
        }
        while let Some(byte) = unread.pop_front() {
            match &mut self.mode {
                DecoderMode::Paste { frame, bytes } => {
                    frame.idle_until = Instant::now() + PASTE_IDLE_TIMEOUT;
                    // Drain oversized paste frames without turning their text
                    // into menu commands.
                    if bytes.len() < MAX_PASTE_FRAME_BYTES {
                        bytes.push(byte);
                    }
                    if let Some(len) = frame.end.push(byte, PASTE_END) {
                        bytes.truncate(bytes.len() - len);
                        let event = (bytes.len() <= MAX_PASTE_BYTES)
                            .then(|| Event::Paste(String::from_utf8_lossy(bytes).into_owned()));
                        self.mode = DecoderMode::default();
                        if event.is_some() {
                            return Ok(event);
                        }
                    }
                    continue;
                }
                DecoderMode::Reply(tail) => {
                    tail.discard(&[byte])?;
                    if !tail.is_pending() {
                        self.resume_interrupted_key();
                    }
                    continue;
                }
                DecoderMode::DiscardCsi if matches!(byte, 0x1b | 0x9b) => {
                    self.mode = DecoderMode::default();
                }
                DecoderMode::DiscardCsi => {
                    if !matches!(byte, 0x20..=0x3f) {
                        self.resume_interrupted_key();
                    }
                    continue;
                }
                DecoderMode::Key(_) => {}
            }
            let DecoderMode::Key(key) = &mut self.mode else {
                unreachable!()
            };
            if matches!(key.timing, KeyPrefixTiming::Escape(_)) {
                key.timing = KeyPrefixTiming::None;
            }
            let possible_string =
                key.bytes.starts_with(b"\x1bP") || key.bytes.starts_with(b"\x1b]");
            if byte == 0x9b {
                let text = key.bytes.strip_prefix(b"\x1b").unwrap_or(&key.bytes);
                if text
                    .first()
                    .is_some_and(|byte| (0xc0..=0xf7).contains(byte))
                {
                    let mut utf8 = Utf8Boundary::default();
                    utf8.advance(text);
                    if !utf8.continuation(byte) {
                        key.bytes.clear();
                    }
                }
            }
            if key.bytes.len() > 1
                && !possible_string
                && (byte == 0x1b
                    || (byte == 0x9b
                        && key.bytes.starts_with(b"\x1b[")
                        && !key.bytes.starts_with(b"\x1b[M")))
            {
                // A reply may begin in the middle of a split key. Keep the
                // old prefix until the new sequence is classified.
                if self.interrupted_prefix.is_empty() {
                    std::mem::swap(&mut self.interrupted_prefix, &mut key.bytes);
                } else {
                    key.bytes.clear();
                }
            }
            if key.bytes.is_empty() {
                let introducer: &[u8] = match byte {
                    0x90 => b"\x1bP",
                    0x9b => b"\x1b[",
                    0x9d => b"\x1b]",
                    _ => &[],
                };
                if !introducer.is_empty() {
                    key.bytes.extend_from_slice(introducer);
                    key.hold_clipboard_prefix(*clipboard_reply_outstanding);
                    continue;
                }
            }
            key.bytes.push(byte);
            if key.bytes == PASTE_START {
                self.interrupted_prefix.clear();
                self.mode = DecoderMode::Paste {
                    frame: PendingPaste {
                        end: Default::default(),
                        idle_until: Instant::now() + PASTE_IDLE_TIMEOUT,
                    },
                    bytes: Vec::new(),
                };
                continue;
            }

            if let Some((kind, size)) = string_reply_header(&key.bytes, Utf8Boundary::default())
                && key.bytes.len() == size
            {
                if kind == StringReplyKind::Clipboard {
                    *clipboard_reply_outstanding = false;
                }
                let mut tail = ReplyTail::default();
                tail.start(kind, StringEnd::default());
                self.mode = DecoderMode::Reply(tail);
                continue;
            }
            if clipboard_header_prefix(&key.bytes) {
                key.hold_clipboard_prefix(*clipboard_reply_outstanding);
                continue;
            }
            key.timing = KeyPrefixTiming::None;
            if dcs_header_prefix(&key.bytes) {
                continue;
            }
            // ESC P and ESC ] can also be Alt keys. Replay any bytes we
            // looked at while checking for a reply header.
            if possible_string {
                for byte in key.bytes.drain(2..).rev() {
                    unread.push_front(byte);
                }
            }
            if key.bytes.len() >= MAX_CSI_BYTES
                && key.bytes.starts_with(b"\x1b[")
                && matches!(byte, 0x20..=0x3f)
            {
                self.mode = DecoderMode::DiscardCsi;
                continue;
            }
            let csi_boundary = at_csi_boundary(&key.bytes);
            let parsed = if csi_boundary
                && matches!(
                    plain_cursor_report(&key.bytes),
                    Some((CursorReportKind::Unambiguous, _))
                ) {
                Ok(None)
            } else {
                terminput::Event::parse_from(&key.bytes)
            };
            if matches!(parsed, Ok(None)) && !csi_boundary {
                continue;
            }
            let complete_csi = csi_boundary && matches!(key.bytes.last(), Some(0x40..=0x7e));
            key.bytes.clear();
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

    fn resume_interrupted_key(&mut self) {
        self.mode = DecoderMode::Key(KeyPrefix {
            bytes: std::mem::take(&mut self.interrupted_prefix),
            timing: KeyPrefixTiming::None,
        });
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

    use super::super::reply::CLIPBOARD_REPLY_LIMIT;
    use super::super::reply::Query;
    use super::*;
    use crate::demo;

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
        for &byte in &CLIPBOARD_REPLY_HEADERS[0][..CLIPBOARD_REPLY_HEADERS[0].len() - 1] {
            let mut unread = VecDeque::from([byte]);
            assert!(
                decoder
                    .next_event(&mut unread, &mut reply_outstanding)
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                decoder.mode,
                DecoderMode::Key(KeyPrefix {
                    timing: KeyPrefixTiming::Clipboard(_),
                    ..
                })
            ));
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
        assert!(!input.clipboard_reply_outstanding);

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
        assert!(input.clipboard_reply_outstanding);
    }

    #[test]
    fn reply_preserves_navigation_mouse_and_paste_in_order() {
        let (mut terminal, mut input) = input_pair();
        input.unread.push_back(0xc3);
        input.stream.utf8.advance(b"\xc3");
        terminal
            .write_all(b"\xa9\x1b[1;5A\x1b[<64;3;2M\x1b[200~q\x1b[201~\x1b[?63;4;7c")
            .unwrap();
        let reply = input
            .read_reply(&Reply::Da1, Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(reply, b"\x1b[?63;4;7c");

        let mut unread = std::mem::take(&mut input.unread);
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
        assert!(
            matches!(decoder.mode, DecoderMode::Key(KeyPrefix { bytes, .. }) if bytes.is_empty())
        );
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
            assert!(
                matches!(&decoder.mode, DecoderMode::Paste { bytes, .. } if bytes.len() == MAX_PASTE_FRAME_BYTES)
            );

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
        let DecoderMode::Paste { frame, .. } = &mut decoder.mode else {
            panic!("expected an unfinished bracketed paste");
        };
        frame.idle_until = Instant::now();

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
            assert_eq!(input.clipboard_reply_outstanding, expected.is_empty());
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
        assert!(input.clipboard_reply_outstanding);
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
                let mut tail = ReplyTail::default();
                let mut clipboard_reply_outstanding = clipboard_reply_outstanding;
                let mut captured = Vec::new();
                capture
                    .append(
                        &mut tail,
                        &mut clipboard_reply_outstanding,
                        b"\x1b[A\xc3\x9d52;",
                        &mut captured,
                    )
                    .unwrap();
                for &byte in *header {
                    capture
                        .append(
                            &mut tail,
                            &mut clipboard_reply_outstanding,
                            &[byte],
                            &mut captured,
                        )
                        .unwrap();
                    assert_eq!(captured, b"\x1b[A\xc3\x9d52;");
                }
                capture
                    .append(
                        &mut tail,
                        &mut clipboard_reply_outstanding,
                        b"c;qqqq\x1b",
                        &mut captured,
                    )
                    .unwrap();
                assert_eq!(captured, b"\x1b[A\xc3\x9d52;");
                capture
                    .append(
                        &mut tail,
                        &mut clipboard_reply_outstanding,
                        b"\\\x1b[O",
                        &mut captured,
                    )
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
                let mut clipboard_reply_outstanding = false;
                let mut captured = Vec::new();
                for &byte in &bytes {
                    capture
                        .append(
                            &mut tail,
                            &mut clipboard_reply_outstanding,
                            &[byte],
                            &mut captured,
                        )
                        .unwrap();
                    assert!(!tail.is_pending());
                    assert!(capture.prefix_deadline.is_none() || captured.is_empty());
                }
                assert_eq!(captured, bytes);
                assert!(!capture.paste.active);

                capture
                    .append(
                        &mut tail,
                        &mut clipboard_reply_outstanding,
                        b"\x1b]52;c;late\x07q",
                        &mut captured,
                    )
                    .unwrap();
                assert_eq!(&captured[bytes.len()..], b"q");
            }
        }
    }

    #[test]
    fn raw_capture_releases_an_idle_escape_without_a_clipboard_expectation() {
        let mut capture = ClipboardCapture::default();
        let mut tail = ReplyTail::default();
        let mut clipboard_reply_outstanding = false;
        let mut captured = Vec::new();
        capture
            .append(
                &mut tail,
                &mut clipboard_reply_outstanding,
                b"\x1b",
                &mut captured,
            )
            .unwrap();
        assert!(captured.is_empty());
        assert!(capture.prefix_deadline.is_some());

        capture.prefix_deadline = Some(Instant::now());
        capture.flush_idle_input(clipboard_reply_outstanding, &mut captured);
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
        assert!(
            matches!(&decoder.mode, DecoderMode::Key(KeyPrefix { bytes, .. }) if bytes == b"\x1b[")
        );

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
    #[test]
    fn reading_a_complete_reply_leaves_following_keys_in_the_input_stream() {
        let (mut output, mut input) = input_pair();
        let after = b"\x1b[D";
        output.write_all(b"q\x1b[6;11R\x1b[D").unwrap();
        let reply = input
            .read_reply(
                &Query::CURSOR_POSITION.reply,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(reply, b"\x1b[6;11R");
        assert_eq!(input.unread, [b'q']);
        assert_eq!(input.stream.read_ahead, *after);
    }

    #[test]
    fn a_private_mode_query_matches_only_the_requested_mode_and_preserves_keys() {
        use std::io::Read;

        let (mut terminal, mut input) = UnixStream::pair().unwrap();
        let wait = Duration::from_secs(1);
        terminal.set_read_timeout(Some(wait)).unwrap();
        let query = Query::private_mode(1004);
        query.send(&mut input).unwrap();

        let mut request = [0; b"\x1b[?1004$p".len()];
        terminal.read_exact(&mut request).unwrap();
        assert_eq!(&request, b"\x1b[?1004$p");
        terminal
            .write_all(b"\x1b[A\x1b[?2004;1$y\x1b[?1004;2$y")
            .unwrap();

        let mut input = Input::from_tty(input.into()).unwrap();
        let reply = input
            .read_reply(&query.reply, Instant::now() + wait)
            .unwrap();

        assert_eq!(reply, b"\x1b[?1004;2$y");
        assert_eq!(input.unread, *b"\x1b[A\x1b[?2004;1$y");
    }

    #[test]
    fn raw_probe_accepts_a_row_one_report_when_no_other_report_arrives() {
        use std::net::Shutdown;

        let (mut output, mut input) = input_pair();
        output.write_all(b"a\x1b[1;2Rq").unwrap();
        output.shutdown(Shutdown::Write).unwrap();
        let reply = input
            .read_reply(
                &Query::CURSOR_POSITION.reply,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(reply, b"\x1b[1;2R");
        assert_eq!(input.unread, *b"aq");
    }

    #[test]
    fn the_raw_probe_preserves_split_utf8_and_accepts_standalone_c1_replies() {
        let (mut output, mut input) = input_pair();
        input.unread.push_back(0xc3);
        input.stream.utf8.advance(b"\xc3");
        output
            .write_all(b"\x9d52;\xc3\x901$s\xc3\x9b?63;4;7c")
            .unwrap();
        output.write_all(b"\x901$s\xc3\x9cA\x9c").unwrap();
        output.write_all(b"\x9d52;c;dA==\x9c\x9b?65;4;7c").unwrap();
        let reply = input
            .read_reply(&Reply::Da1, Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(reply, b"\x9b?65;4;7c");
        assert_eq!(input.unread, *b"\xc3\x9d52;\xc3\x901$s\xc3\x9b?63;4;7c");
    }

    #[test]
    fn a_dcs_reply_can_finish_during_the_next_query_without_leaking_its_tail() {
        let (mut output, mut input) = input_pair();
        output.write_all(b"x\x1bP1$r63;1\"p\x1b").unwrap();
        let first = input
            .read_reply(
                &Query::CONFORMANCE_LEVEL.reply,
                Instant::now() + Duration::from_millis(100),
            )
            .unwrap();
        assert!(first.is_empty());
        assert!(input.reply_tail.is_pending());
        assert_eq!(input.unread, [b'x']);

        output.write_all(b"\\q\x1b[?63;4;7c").unwrap();
        let next = input
            .read_reply(&Reply::Da1, Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(next, b"\x1b[?63;4;7c");
        assert_eq!(input.unread, [b'x', b'q']);
    }

    #[test]
    fn clipboard_probe_accepts_a_delayed_reply_and_supports_cancellation() {
        let (mut output, mut input) = input_pair();
        let clipboard = Query::CLIPBOARD.reply;
        let reply = b"\x1b]52;c;dGVzdA==\x07";
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(350));
                output.write_all(reply).unwrap();
            });
            assert_eq!(
                input
                    .read_reply(&clipboard, Instant::now() + demo::CLIPBOARD_REPLY_TIMEOUT)
                    .unwrap(),
                reply,
            );
        });
        output.write_all(b"\x03").unwrap();
        assert!(
            input
                .read_reply(&clipboard, Instant::now() + Duration::from_secs(1))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_oversize_clipboard_reply_is_drained_without_decoding_keys() {
        let (mut output, mut input) = input_pair();
        output
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let clipboard = Query::CLIPBOARD.reply;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                output.write_all(b"q\x1b]52;c;").unwrap();
                output
                    .write_all(&vec![b'A'; CLIPBOARD_REPLY_LIMIT])
                    .unwrap();
                output.write_all(b"\x1b\\k").unwrap();
            });
            let error = input
                .read_reply(&clipboard, Instant::now() + Duration::from_secs(3))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
            assert_eq!(input.unread, [b'q']);
        });
        if input.stream.read_ahead.is_empty() {
            input
                .stream
                .fill_probe_buffer(input.tty.as_fd(), Instant::now() + Duration::from_secs(1))
                .unwrap();
        }
        assert_eq!(input.stream.read_ahead, [b'k']);
    }
}

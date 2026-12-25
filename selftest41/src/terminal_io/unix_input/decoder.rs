//! Decode menu events and remove late string replies from raw captures.

use std::collections::VecDeque;
use std::io;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::Event;

use super::super::paste::PASTE_END;
use super::super::paste::PASTE_IDLE_TIMEOUT;
use super::super::paste::PASTE_START;
use super::super::paste::PasteFraming;
use super::super::paste::PendingPaste;
use super::super::reply::CursorReportKind;
use super::super::reply::HeaderMatch;
use super::super::reply::HeaderRecovery;
use super::super::reply::HeaderTiming;
use super::super::reply::REPLY_RECOVERY_TIMEOUT;
use super::super::reply::ReplyHeaders;
use super::super::reply::ReplyPrefixBuffer;
use super::super::reply::ReplyTail;
use super::super::reply::StringReplyKind;
use super::super::reply::match_header;
use super::super::reply::plain_cursor_report;
use super::stream::TtyBytePipeline;
use crate::reply_bytes::Utf8Boundary;

pub(super) const ESCAPE_DELAY: Duration = Duration::from_millis(25);
const CLIPBOARD_ESCAPE_DELAY: Duration = Duration::from_millis(250);
pub(super) const MAX_CSI_BYTES: usize = 1024;
const MAX_PASTE_BYTES: usize = 1024 * 1024;
// Leave room for the longest terminator and one byte to detect overflow.
pub(super) const MAX_PASTE_FRAME_BYTES: usize = MAX_PASTE_BYTES + b"\x1b[201~".len() + 1;
#[derive(Default)]
pub(super) struct ClipboardCapture {
    pub(super) prefix: ReplyPrefixBuffer<u8>,
    utf8: Utf8Boundary,
    pub(super) paste: PasteFraming,
    paste_idle_until: Option<Instant>,
}

impl ClipboardCapture {
    pub(super) fn wait_until(
        &self,
        tail: &ReplyTail,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let deadline = self
            .paste_idle_until
            .map_or(deadline, |until| deadline.min(until));
        tail.wait_until(self.prefix.wait_until(deadline, Instant::now())?)
    }

    pub(super) fn flush_idle_input(
        &mut self,
        captured: &mut Vec<u8>,
    ) {
        captured.extend(self.prefix.release_expired(Instant::now()));
    }

    pub(super) fn expire_paste(&mut self) {
        if self
            .paste_idle_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.paste = PasteFraming::default();
            self.paste_idle_until = None;
        }
    }

    pub(super) fn append(
        &mut self,
        tail: &mut ReplyTail,
        reply_outstanding: &mut bool,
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
            let timing = if *reply_outstanding {
                CLIPBOARD_TIMING
            } else {
                HeaderTiming {
                    escape: ESCAPE_DELAY,
                    partial: ESCAPE_DELAY,
                    require_clipboard: false,
                }
            };
            let step = self.prefix.push(
                byte,
                &[byte],
                !continuation,
                ReplyHeaders::Clipboard,
                timing,
                Instant::now(),
            );
            captured.extend(step.released.into_iter().chain(step.input));
            if let Some((kind, _)) = step.reply {
                *reply_outstanding = false;
                tail.start(kind);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct EventDecoder {
    pub(super) mode: DecoderMode,
    interrupted_prefix: Vec<u8>,
}

pub(super) enum DecoderMode {
    Key(KeyPrefix),
    Paste { frame: PendingPaste, bytes: Vec<u8> },
    DiscardCsi,
}

impl Default for DecoderMode {
    fn default() -> Self {
        Self::Key(KeyPrefix::default())
    }
}

#[derive(Default)]
pub(super) struct KeyPrefix {
    pub(super) bytes: Vec<u8>,
    pub(super) recovery: Option<HeaderRecovery>,
    escape_until: Option<Instant>,
}

const CLIPBOARD_TIMING: HeaderTiming = HeaderTiming {
    escape: CLIPBOARD_ESCAPE_DELAY,
    partial: REPLY_RECOVERY_TIMEOUT,
    require_clipboard: true,
};

impl KeyPrefix {
    fn hold_clipboard_prefix(
        &mut self,
        reply_outstanding: bool,
    ) {
        // Permission prompts can outlast the query. Start recovery when bytes
        // arrive.
        if reply_outstanding {
            self.recovery = Some(HeaderRecovery::hold(
                &self.bytes,
                StringReplyKind::Clipboard,
                CLIPBOARD_TIMING,
                Instant::now(),
            ));
        }
    }
}

impl EventDecoder {
    pub(super) fn retain_key_prefix(
        &mut self,
        unread: &mut VecDeque<u8>,
    ) {
        if let DecoderMode::Key(key) = &mut self.mode {
            for byte in std::mem::take(key).bytes.into_iter().rev() {
                unread.push_front(byte);
            }
        }
    }

    pub(super) fn escape_wait_until(
        &mut self,
        deadline: Instant,
    ) -> Instant {
        let DecoderMode::Key(key) = &mut self.mode else {
            return deadline;
        };
        if key.recovery.is_some() || !matches!(key.bytes.as_slice(), b"\x1b" | b"\x1b]" | b"\x1bP")
        {
            return deadline;
        }
        // Keep the escape deadline across redraws while the key is ambiguous.
        let until = *key
            .escape_until
            .get_or_insert_with(|| Instant::now() + ESCAPE_DELAY);
        deadline.min(until)
    }

    pub(super) fn recovery_deadline(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        if let DecoderMode::Key(key) = &self.mode
            && let Some(recovery) = key.recovery
        {
            return recovery.wait_until(deadline, Instant::now());
        }
        Ok(deadline)
    }

    pub(super) fn paste_wait_until(
        &self,
        deadline: Instant,
    ) -> Instant {
        match &self.mode {
            DecoderMode::Paste { frame, .. } => deadline.min(frame.idle_until),
            _ => deadline,
        }
    }

    pub(super) fn finish_escape(
        &mut self,
        wait_until: Instant,
    ) -> Option<Event> {
        let DecoderMode::Key(key) = &mut self.mode else {
            return None;
        };
        let release = key
            .recovery
            .or_else(|| key.escape_until.map(HeaderRecovery::Release))
            .is_some_and(|recovery| recovery.can_release(wait_until));
        if !release {
            return None;
        }
        let event = terminput::Event::parse_from(&key.bytes).ok().flatten();
        *key = KeyPrefix::default();
        self.interrupted_prefix.clear();
        terminput_crossterm::to_crossterm(event?).ok()
    }

    pub(super) fn next_event(
        &mut self,
        unread: &mut VecDeque<u8>,
        clipboard_reply_outstanding: &mut bool,
        stream: &mut TtyBytePipeline,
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
            key.escape_until = None;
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
                    if byte == 0x9d {
                        key.hold_clipboard_prefix(*clipboard_reply_outstanding);
                    } else {
                        key.recovery = None;
                    }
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

            match match_header(&key.bytes, ReplyHeaders::ClipboardAndDcs) {
                HeaderMatch::Complete(kind) => {
                    if kind == StringReplyKind::Clipboard {
                        *clipboard_reply_outstanding = false;
                    }
                    stream.reply_tail.drain_buffered(kind, unread)?;
                    self.resume_interrupted_key();
                    continue;
                }
                HeaderMatch::Prefix(StringReplyKind::Clipboard) => {
                    key.hold_clipboard_prefix(*clipboard_reply_outstanding);
                    continue;
                }
                HeaderMatch::Prefix(StringReplyKind::Dcs) => {
                    key.recovery = None;
                    continue;
                }
                HeaderMatch::Input => key.recovery = None,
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
            ..KeyPrefix::default()
        });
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

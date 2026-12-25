//! Read query replies and raw demo input from the TTY.

use std::io;
use std::os::fd::AsFd;
use std::time::Instant;

use super::super::paste::PASTE_IDLE_TIMEOUT;
use super::super::paste::PasteFraming;
use super::super::paste::PendingPaste;
use super::super::reply::CsiReplyScan;
use super::super::reply::CursorReportKind;
use super::super::reply::Reply;
use super::super::reply::StringReplyFrame;
use super::super::reply::StringReplyKind;
use super::super::reply::plain_cursor_report;
use super::super::reply::string_reply_header;
use super::Input;
use super::stream::input_closed;
use super::stream::read_tty;
use crate::reply_bytes::Utf8Boundary;

// Cap retained input across the whole probe, including pasted bytes.
// The menu has its own, larger limit for pastes read outside a probe.
pub(super) const MAX_PROBE_BYTES: usize = 64 * 1024;
pub(in crate::terminal_io) const CAPTURE_BATCH_BYTES: usize = 4096;

impl Input {
    pub(in crate::terminal_io) fn capture_bytes(
        &mut self,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        // Each raw demo starts after a complete menu event. If a resize or
        // timeout preceded the transition, any prefix still comes first.
        self.decoder.retain_key_prefix(&mut self.unread);

        let mut captured = Vec::new();
        let mut bytes = [0; 256];
        // If a reply tail is already pending, read-ahead precedes its header.
        let buffered_before_reply = self.stream.reply_tail.is_pending();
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
                    &mut self.stream.reply_tail,
                    &mut self.clipboard_reply_outstanding,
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
                .wait_until(&self.stream.reply_tail, deadline)?;
            let count = if !self.stream.has_read_ahead() {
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
            let bytes = self.stream.filter_capture_bytes(&bytes[..count]);
            self.clipboard_capture.append(
                &mut self.stream.reply_tail,
                &mut self.clipboard_reply_outstanding,
                bytes,
                &mut captured,
            )?;
            if Instant::now() >= deadline {
                break;
            }
        }
        self.clipboard_capture
            .wait_until(&self.stream.reply_tail, deadline)?;
        self.clipboard_capture.expire_paste();
        self.clipboard_capture.flush_idle_input(&mut captured);
        Ok(captured)
    }

    pub(in crate::terminal_io) fn retain_captured_tail(
        &mut self,
        bytes: &[u8],
    ) {
        self.unread.extend(bytes);
        let capture = std::mem::take(&mut self.clipboard_capture);
        let count = bytes.len() + capture.prefix.len();
        self.unread.extend(capture.prefix.into_input());
        self.unread.rotate_right(count);
    }
}
pub(super) fn read_terminal_reply(
    input: &mut Input,
    reply: &Reply,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    let fd = input.tty.as_fd();
    let Input {
        unread,
        clipboard_reply_outstanding,
        stream,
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
            || stream.discarded_paste.is_some()
            || unread.len() + bytes.len() < MAX_PROBE_BYTES)
    {
        let mut wait_until = stream.reply_tail.wait_until(deadline)?;
        if paste.active {
            wait_until = wait_until.min(paste_idle_until);
        }
        if !stream.has_read_ahead() {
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
        let Some((byte, continuation)) = stream.next_probe_byte()? else {
            // The next input byte starts at the live stream boundary, not
            // after any partial key kept in unread while discarding the
            // reply.
            utf8 = stream.utf8;
            paste.delimiter.utf8 = stream.utf8;
            csi = CsiReplyScan::default();
            continue;
        };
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
                        stream.discarded_paste = Some(PendingPaste {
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
                stream.reply_tail.drain_frame(frame);
            } else {
                *clipboard_reply_outstanding = true;
            }
            unread.extend(bytes);
            return Ok(Vec::new());
        }
        if frame.is_some() {
            if let Some(reply) = stream.reply_tail.collect_frame(&mut frame, &[byte])? {
                return Ok(reply);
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
            frame = stream.reply_tail.begin_frame(reply, kind, header);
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
    stream.reply_tail.finish_read(deadline, frame)?;
    if unanswered {
        *clipboard_reply_outstanding = true;
    }
    unread.extend(bytes);
    Ok(ambiguous_cursor_report.map_or_else(Vec::new, |range| unread.drain(range).collect()))
}

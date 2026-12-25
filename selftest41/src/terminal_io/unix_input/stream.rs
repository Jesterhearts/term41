//! Keep physical input framing across menu reads, probes and raw capture.

use std::collections::VecDeque;
use std::io;
use std::os::fd::BorrowedFd;
use std::time::Instant;

use rustix::event::PollFd;
use rustix::event::PollFlags;

use super::super::paste::PendingPaste;
use super::super::paste::discard_paste;
use super::super::reply::ReplyTail;
use crate::reply_bytes::Utf8Boundary;
use crate::termination::poll_until;

#[derive(Default)]
pub(super) struct TtyBytePipeline {
    // Bytes read beyond a reply boundary still need their original framing.
    pub(super) read_ahead: VecDeque<u8>,
    pub(super) utf8: Utf8Boundary,
    pub(super) reply_tail: ReplyTail,
    pub(super) discarded_paste: Option<PendingPaste>,
}

impl TtyBytePipeline {
    pub(super) fn has_read_ahead(&self) -> bool {
        !self.read_ahead.is_empty()
    }

    pub(super) fn filter_menu_bytes<'a>(
        &mut self,
        bytes: &'a [u8],
    ) -> io::Result<&'a [u8]> {
        self.utf8.advance(bytes);
        let bytes = self.reply_tail.discard(bytes)?;
        Ok(discard_paste(&mut self.discarded_paste, bytes))
    }

    pub(super) fn filter_capture_bytes<'a>(
        &mut self,
        bytes: &'a [u8],
    ) -> &'a [u8] {
        self.utf8.advance(bytes);
        discard_paste(&mut self.discarded_paste, bytes)
    }

    pub(super) fn next_probe_byte(&mut self) -> io::Result<Option<(u8, bool)>> {
        let byte = self.read_ahead.pop_front().expect("probe buffer has input");
        let continuation = self.utf8.continuation(byte);
        let bytes = self.reply_tail.discard(std::slice::from_ref(&byte))?;
        Ok(
            (!discard_paste(&mut self.discarded_paste, bytes).is_empty())
                .then_some((byte, continuation)),
        )
    }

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

    pub(super) fn take_read_ahead(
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

pub(super) fn read_tty(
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

pub(super) fn read(
    fd: BorrowedFd<'_>,
    bytes: &mut [u8],
) -> io::Result<usize> {
    rustix::io::retry_on_intr(|| rustix::io::read(fd, &mut *bytes)).map_err(io::Error::other)
}

pub(super) fn input_closed() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "terminal input closed")
}

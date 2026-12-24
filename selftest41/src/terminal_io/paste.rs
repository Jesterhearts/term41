//! Bracketed paste framing for raw Unix input.

use std::time::Duration;
use std::time::Instant;

use crate::reply_bytes::Utf8Boundary;

pub(super) const PASTE_IDLE_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const PASTE_START: &[u8] = b"\x1b[200~";
pub(super) const PASTE_END: &[u8] = b"\x1b[201~";

pub(super) struct PendingPaste {
    pub(super) end: PasteDelimiter,
    pub(super) idle_until: Instant,
}

#[derive(Default)]
pub(super) struct PasteDelimiter {
    pub(super) utf8: Utf8Boundary,
    matched: usize,
    c1: bool,
}

impl PasteDelimiter {
    pub(super) fn push(
        &mut self,
        byte: u8,
        delimiter: &[u8],
    ) -> Option<usize> {
        let continuation = self.utf8.continuation(byte);
        match byte {
            0x1b => {
                self.matched = 1;
                self.c1 = false;
            }
            0x9b if !continuation => {
                self.matched = 2;
                self.c1 = true;
            }
            _ if self.matched != 0 && delimiter[self.matched] == byte => {
                self.matched += 1;
                if self.matched == delimiter.len() {
                    self.matched = 0;
                    return Some(delimiter.len() - usize::from(self.c1));
                }
            }
            _ => self.matched = 0,
        }
        None
    }
}

pub(super) fn discard_paste<'a>(
    paste: &mut Option<PendingPaste>,
    bytes: &'a [u8],
) -> &'a [u8] {
    let Some(pending) = paste else {
        return bytes;
    };
    let now = Instant::now();
    if now >= pending.idle_until {
        // An unterminated paste must not swallow input after the user pauses.
        *paste = None;
        return bytes;
    }
    if !bytes.is_empty() {
        pending.idle_until = now + PASTE_IDLE_TIMEOUT;
    }
    if let Some(index) = bytes
        .iter()
        .position(|&byte| pending.end.push(byte, PASTE_END).is_some())
    {
        *paste = None;
        &bytes[index + 1..]
    } else {
        &[]
    }
}

#[derive(Default)]
pub(super) struct PasteFraming {
    pub(super) delimiter: PasteDelimiter,
    pub(super) active: bool,
}

impl PasteFraming {
    pub(super) fn push(
        &mut self,
        byte: u8,
    ) -> Option<usize> {
        let delimiter = if self.active { PASTE_END } else { PASTE_START };
        let len = self.delimiter.push(byte, delimiter)?;
        self.active = !self.active;
        Some(len)
    }
}

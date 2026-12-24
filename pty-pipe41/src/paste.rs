use std::io;
use std::ops::Range;

pub(super) const MAX_PASTE_WRITE: usize = 4096;

/// An uninterrupted run of same-width editing keys in an encoded edit.
#[derive(Debug, PartialEq, Eq)]
pub struct EditKeyRun {
    /// Byte offsets in the whole edit.
    pub range: Range<usize>,
    /// Number of bytes per key in this run.
    pub key_len: usize,
}

pub(super) enum EditKeys {
    // The original byte-only API does not carry key boundaries.
    Legacy,
    Encoded(Vec<EditKeyRun>),
}

impl EditKeys {
    fn finish_partial_key(
        &self,
        bytes: &[u8],
        edit_start: usize,
        offset: usize,
    ) -> usize {
        match self {
            Self::Legacy => legacy_key_end(&bytes[edit_start..offset], offset),
            Self::Encoded(runs) => {
                let index = runs.partition_point(|run| run.range.end <= offset);
                let Some(run) = runs.get(index).filter(|run| run.range.start < offset) else {
                    return offset;
                };
                let relative_offset = offset - run.range.start;
                run.range.start + relative_offset.next_multiple_of(run.key_len)
            }
        }
    }
}

pub(super) struct PastePlan {
    spans: Vec<PasteSpan>,
    edit_keys: EditKeys,
}

impl PastePlan {
    pub(super) fn new(
        data: &[u8],
        spans: impl IntoIterator<Item = Range<usize>>,
        bracketed: bool,
        edit_keys: EditKeys,
    ) -> io::Result<Self> {
        let mut checked = Vec::new();
        let mut end = 0;
        for span in spans {
            if span.start < end {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            end = span.end;
            checked.push(PasteSpan::new(data, span, bracketed)?);
        }
        if let EditKeys::Encoded(runs) = &edit_keys {
            let mut end = 0;
            for run in runs {
                let index = checked.partition_point(|span| span.range.end <= run.range.start);
                if run.range.start < end
                    || run.range.is_empty()
                    || run.range.end > data.len()
                    || run.key_len == 0
                    || !(run.range.end - run.range.start).is_multiple_of(run.key_len)
                    || checked
                        .get(index)
                        .is_some_and(|span| span.range.start < run.range.end)
                {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                end = run.range.end;
            }
        }
        Ok(Self {
            spans: checked,
            edit_keys,
        })
    }

    pub(super) fn cursor(&self) -> PasteWriteCursor<'_> {
        PasteWriteCursor {
            spans: &self.spans,
            edit_keys: &self.edit_keys,
            edit_start: 0,
            cancel_prefix_end: None,
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let key_bytes = match &self.edit_keys {
            EditKeys::Legacy => 0,
            EditKeys::Encoded(runs) => runs.capacity() * size_of::<EditKeyRun>(),
        };
        self.spans.capacity() * size_of::<PasteSpan>() + key_bytes
    }
}

struct PasteSpan {
    range: Range<usize>,
    frame_len: usize,
}

impl PasteSpan {
    fn new(
        data: &[u8],
        range: Range<usize>,
        bracketed: bool,
    ) -> io::Result<Self> {
        let data = data.get(range.clone()).ok_or(io::ErrorKind::InvalidInput)?;
        let frame_len = if !bracketed {
            0
        } else if data
            .strip_prefix(b"\x1b[200~")
            .is_some_and(|body| body.ends_with(b"\x1b[201~"))
        {
            6
        } else if data
            .strip_prefix(b"\x9b200~")
            .is_some_and(|body| body.ends_with(b"\x9b201~"))
        {
            5
        } else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        Ok(Self { range, frame_len })
    }

    fn canceled_range(
        &self,
        bytes: &[u8],
        offset: usize,
        cancel_prefix_end: &mut Option<usize>,
    ) -> Option<Range<usize>> {
        if offset == self.range.start {
            return None;
        }

        let close = self.range.end - self.frame_len;
        // Finish any partial opening frame or UTF-8 character before skipping
        // to the closing frame. Keep the same boundary across short or retried
        // writes.
        let prefix_end = *cancel_prefix_end.get_or_insert_with(|| {
            let mut boundary = offset.max(self.range.start + self.frame_len);
            while boundary < close && bytes[boundary] & 0xc0 == 0x80 {
                boundary += 1;
            }
            boundary
        });
        if offset < prefix_end {
            Some(offset..prefix_end)
        } else if self.frame_len != 0 {
            Some(offset.max(close)..self.range.end)
        } else {
            None
        }
    }
}

pub(super) struct PasteWriteCursor<'a> {
    spans: &'a [PasteSpan],
    edit_keys: &'a EditKeys,
    edit_start: usize,
    cancel_prefix_end: Option<usize>,
}

impl PasteWriteCursor<'_> {
    pub(super) fn next_range(
        &mut self,
        bytes: &[u8],
        offset: usize,
        canceled: bool,
    ) -> Option<Range<usize>> {
        while let [span, rest @ ..] = self.spans
            && offset >= span.range.end
        {
            self.spans = rest;
            self.edit_start = span.range.end;
            self.cancel_prefix_end = None;
        }

        let span = self.spans.first();
        let range = if let Some(span) = span.filter(|span| offset >= span.range.start) {
            if canceled {
                span.canceled_range(bytes, offset, &mut self.cancel_prefix_end)?
            } else {
                offset..span.range.end
            }
        } else {
            let mut end = span.map_or(bytes.len(), |span| span.range.start);
            if canceled {
                end = end.min(
                    self.edit_keys
                        .finish_partial_key(bytes, self.edit_start, offset),
                );
            }
            offset..end
        };
        let end = range.end.min(range.start + MAX_PASTE_WRITE);
        (range.start < end).then_some(range.start..end)
    }
}

fn legacy_key_end(
    bytes: &[u8],
    offset: usize,
) -> usize {
    if bytes.ends_with(b"\x1b[") || bytes.ends_with(b"\x1bO") {
        offset + 1
    } else if bytes.ends_with(b"\x1b") {
        offset + 2
    } else if bytes.iter().rev().take_while(|&&byte| byte == 0x18).count() % 2 == 1 {
        offset + 1
    } else {
        offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TEST_TIMEOUT;
    use crate::writer::tests::stepped_writer;

    #[test]
    fn encoded_key_runs_cannot_end_mid_key_or_cross_into_paste() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        for range in [0..2, 1..4] {
            let result = writer.write_encoded_edit_with_pastes(
                b"\x1b[Cpaste".to_vec(),
                std::iter::once(3..8),
                false,
                vec![EditKeyRun { range, key_len: 3 }],
                None,
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        }
        assert!(!writer.has_pending_paste());
        writer.write_reply(b"reply").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"reply");
        respond.send(Ok(5)).unwrap();
    }

    #[test]
    fn canceled_bracketed_paste_finishes_partial_framing_before_interrupt() {
        for (open, close) in [
            (b"\x1b[200~".as_slice(), b"\x1b[201~".as_slice()),
            (b"\x9b200~", b"\x9b201~"),
        ] {
            let body = "\u{e9}".repeat(MAX_PASTE_WRITE);
            let paste = [open, body.as_bytes(), close].concat();
            for offset in [0, 1, open.len() + 1, MAX_PASTE_WRITE] {
                let (mut writer, attempted, respond) = stepped_writer(paste.len() * 2);
                writer.begin_deferred_write().unwrap();
                writer.write(b"\r").unwrap();
                writer.finish_deferred_paste(&paste, true).unwrap();
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    paste[..MAX_PASTE_WRITE]
                );
                writer.write_reply(b"!").unwrap();
                writer.write_interrupt(b"\x03", 0).unwrap();
                if offset == 0 {
                    respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
                } else {
                    respond.send(Ok(offset)).unwrap();
                    let mut boundary = offset.max(open.len());
                    if (boundary - open.len()) % 2 != 0 {
                        boundary += 1;
                    }
                    if boundary != offset {
                        assert_eq!(
                            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                            paste[offset..boundary]
                        );
                        respond.send(Ok(boundary - offset)).unwrap();
                    }
                    assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), close);
                    respond.send(Ok(1)).unwrap();
                    assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), close[1..]);
                    respond.send(Ok(close.len() - 1)).unwrap();
                }
                assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x03");
                respond.send(Ok(1)).unwrap();
            }
        }
    }

    #[test]
    fn interrupted_raw_paste_finishes_only_the_partial_utf8_character() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let paste = "a\u{1f980} discarded".as_bytes();
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.finish_deferred_paste(paste, false).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), paste);
        writer.write_reply(b"reply").unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        respond.send(Ok(2)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), &paste[2..5]);
        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), &paste[3..5]);
        respond.send(Ok(2)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x03");
        respond.send(Ok(1)).unwrap();
    }

    #[test]
    fn byte_only_edit_finishes_a_partial_editor_cursor_key() {
        let edit = b"\x1bOC\x7f\x1b[200~paste\x1b[201~\x1b[D";
        let frame_end = edit.len() - 3;
        for interrupt_suffix in [false, true] {
            let (mut writer, attempted, respond) = stepped_writer(8192);
            writer
                .write_edit_paste(edit.to_vec(), 4..frame_end, true)
                .unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), &edit[..4]);
            let (partial, cleanup) = if interrupt_suffix {
                respond.send(Ok(4)).unwrap();
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    &edit[4..frame_end]
                );
                respond.send(Ok(frame_end - 4)).unwrap();
                assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x1b[D");
                (2, b"D".as_slice())
            } else {
                (1, b"OC".as_slice())
            };
            writer.write_interrupt(b"\x03", 0).unwrap();
            respond.send(Ok(partial)).unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), cleanup);
            respond.send(Ok(cleanup.len())).unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x03");
            respond.send(Ok(1)).unwrap();
        }
    }

    #[test]
    fn interrupt_uses_encoded_key_runs_across_short_and_retried_writes() {
        let key = b"\x1b[1;5D";
        let keys = [key.as_slice(), key].concat();
        let edit = [keys.as_slice(), b"paste"].concat();
        for offset in [key.len(), key.len() + 2] {
            let (mut writer, attempted, respond) = stepped_writer(8192);
            let delivery = writer
                .write_encoded_edit_with_pastes(
                    edit.clone(),
                    std::iter::once(keys.len()..edit.len()),
                    false,
                    vec![EditKeyRun {
                        range: 0..keys.len(),
                        key_len: key.len(),
                    }],
                    None,
                )
                .unwrap();
            writer.write_followup(&delivery, b"\r", true).unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), keys);
            writer.write_interrupt(b"\x03", 0).unwrap();
            respond.send(Ok(offset)).unwrap();

            if offset > key.len() {
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    &keys[offset..]
                );
                respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    &keys[offset..]
                );
                respond.send(Ok(1)).unwrap();
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    &keys[offset + 1..]
                );
                respond.send(Ok(keys.len() - offset - 1)).unwrap();
            }
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x03");
            respond.send(Ok(1)).unwrap();
            assert!(delivery.discarded());
        }
    }
}

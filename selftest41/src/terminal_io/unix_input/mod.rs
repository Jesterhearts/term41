use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::Event;
use crossterm::terminal;
use rustix::event::PollFd;
use rustix::event::PollFlags;
use signal_hook::SigId;

use super::reply::Reply;
use crate::termination;
use crate::termination::poll_until;

mod decoder;
mod probe;
mod stream;

use decoder::ClipboardCapture;
use decoder::EventDecoder;
pub(super) use probe::CAPTURE_BATCH_BYTES;
use stream::TtyBytePipeline;
use stream::input_closed;
use stream::read;

pub(crate) struct Input {
    tty: OwnedFd,
    // Keep read-ahead and bytes skipped by a reply in wire order. Decode only
    // up to the event the caller requested, so a query or raw demo can start
    // without taking bytes away from a key that follows that event.
    unread: VecDeque<u8>,
    decoder: EventDecoder,
    clipboard_capture: ClipboardCapture,
    clipboard_reply_outstanding: bool,
    // Track the physical TTY stream across read-ahead, queries and capture.
    stream: TtyBytePipeline,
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
            clipboard_capture: ClipboardCapture::default(),
            clipboard_reply_outstanding: false,
            stream: TtyBytePipeline::default(),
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
                &mut self.clipboard_reply_outstanding,
                &mut self.stream,
            )? {
                return Ok(Some(event));
            }
            let wait_until = self.decoder.paste_wait_until(deadline);
            let wait_until = self.decoder.escape_wait_until(wait_until);
            let wait_until = self.poll_deadline(wait_until)?;
            let count = if !self.stream.has_read_ahead() {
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
            self.unread
                .extend(self.stream.filter_menu_bytes(&bytes[..count])?);
        }
    }

    fn poll_deadline(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        self.stream
            .reply_tail
            .wait_until(self.decoder.recovery_deadline(deadline)?)
    }

    pub(super) fn read_reply(
        &mut self,
        reply: &Reply,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        probe::read_terminal_reply(self, reply, deadline)
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.resize_signal);
    }
}

#[cfg(test)]
pub(crate) fn test_terminal_input() -> (UnixStream, Input) {
    let (terminal, tty) = UnixStream::pair().unwrap();
    (terminal, Input::from_tty(tty.into()).unwrap())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use crossterm::event::MouseEventKind;

    use super::super::paste::PASTE_END;
    use super::super::paste::PASTE_IDLE_TIMEOUT;
    use super::super::paste::PASTE_START;
    use super::super::reply::CLIPBOARD_REPLY_HEADERS;
    use super::super::reply::CLIPBOARD_REPLY_LIMIT;
    use super::super::reply::Query;
    use super::super::reply::REPLY_RECOVERY_TIMEOUT;
    use super::super::reply::ReplyTail;
    use super::decoder::DecoderMode;
    use super::decoder::ESCAPE_DELAY;
    use super::decoder::KeyPrefix;
    use super::decoder::MAX_CSI_BYTES;
    use super::decoder::MAX_PASTE_FRAME_BYTES;
    use super::probe::MAX_PROBE_BYTES;
    use super::test_terminal_input as input_pair;
    use super::*;
    use crate::demo;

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
        let mut stream = TtyBytePipeline::default();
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
                    .next_event(&mut unread, &mut false, &mut stream)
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
        let mut stream = TtyBytePipeline::default();
        let mut reply_outstanding = true;
        for &byte in &CLIPBOARD_REPLY_HEADERS[0][..CLIPBOARD_REPLY_HEADERS[0].len() - 1] {
            let mut unread = VecDeque::from([byte]);
            assert!(
                decoder
                    .next_event(&mut unread, &mut reply_outstanding, &mut stream)
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                decoder.mode,
                DecoderMode::Key(KeyPrefix {
                    recovery: Some(_),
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
        let mut stream = TtyBytePipeline::default();
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
            Some(Event::Key(KeyCode::Char('\u{00e9}').into()))
        );
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
            Some(Event::Key(KeyEvent::new(
                KeyCode::Up,
                KeyModifiers::CONTROL
            )))
        );
        assert!(
            matches!(decoder.next_event(&mut unread, &mut false, &mut stream).unwrap(), Some(Event::Mouse(mouse)) if mouse.kind == MouseEventKind::ScrollUp && mouse.column == 2 && mouse.row == 1)
        );
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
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
                let mut stream = TtyBytePipeline::default();
                let frame = [start, payload, end].concat();
                let mut unread = VecDeque::new();
                for &byte in &frame[..frame.len() - 1] {
                    unread.push_back(byte);
                    assert_eq!(
                        decoder
                            .next_event(&mut unread, &mut false, &mut stream)
                            .unwrap(),
                        None
                    );
                }
                unread.extend(b"~q");
                assert_eq!(
                    decoder
                        .next_event(&mut unread, &mut false, &mut stream)
                        .unwrap(),
                    Some(Event::Paste(String::from_utf8_lossy(payload).into_owned()))
                );
                assert_eq!(
                    decoder
                        .next_event(&mut unread, &mut false, &mut stream)
                        .unwrap(),
                    Some(Event::Key(KeyCode::Char('q').into()))
                );
            }
        }
    }

    #[test]
    fn c1_paste_delimiters_after_invalid_utf8_leads_are_still_controls() {
        for lead in [0xc0, 0xe0, 0xf4, 0xf5] {
            let mut decoder = EventDecoder::default();
            let mut stream = TtyBytePipeline::default();
            let mut unread = VecDeque::from([lead]);
            unread.extend(b"\x9b200~");
            unread.push_back(lead);
            unread.extend(b"\x9b201~");
            assert_eq!(
                decoder
                    .next_event(&mut unread, &mut false, &mut stream)
                    .unwrap(),
                Some(Event::Paste(String::from("\u{fffd}")))
            );
        }
    }

    #[test]
    fn an_oversize_paste_does_not_emit_text_or_consume_the_next_key() {
        for end in [b"\x1b[201~".as_slice(), b"\x9b201~"] {
            let mut decoder = EventDecoder::default();
            let mut stream = TtyBytePipeline::default();
            let mut unread = VecDeque::from(PASTE_START.to_vec());
            unread.extend(std::iter::repeat_n(b'q', MAX_PASTE_FRAME_BYTES + 1));
            assert_eq!(
                decoder
                    .next_event(&mut unread, &mut false, &mut stream)
                    .unwrap(),
                None
            );
            assert!(
                matches!(&decoder.mode, DecoderMode::Paste { bytes, .. } if bytes.len() == MAX_PASTE_FRAME_BYTES)
            );

            unread.extend(end);
            unread.push_back(b'j');
            assert_eq!(
                decoder
                    .next_event(&mut unread, &mut false, &mut stream)
                    .unwrap(),
                Some(Event::Key(KeyCode::Char('j').into()))
            );
        }
    }

    #[test]
    fn an_idle_paste_is_abandoned_before_decoding_the_next_key() {
        let mut decoder = EventDecoder::default();
        let mut stream = TtyBytePipeline::default();
        let mut unread = VecDeque::from(b"\x1b[200~q\x1b[20".to_vec());
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
            None
        );
        let DecoderMode::Paste { frame, .. } = &mut decoder.mode else {
            panic!("expected an unfinished bracketed paste");
        };
        frame.idle_until = Instant::now();

        unread.push_back(b'j');
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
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
        assert!(input.stream.discarded_paste.is_some());

        terminal.write_all(b"1~j").unwrap();
        for byte in ['q', 'j'] {
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char(byte).into()))
            );
        }
        assert!(input.stream.discarded_paste.is_none());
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
        input.stream.discarded_paste.as_mut().unwrap().idle_until = Instant::now();

        terminal.write_all(b"j").unwrap();
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Char('j').into()))
        );
        assert!(input.stream.discarded_paste.is_none());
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
                    assert!(!capture.prefix.has_prefix() || captured.is_empty());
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
        assert!(capture.prefix.has_prefix());

        capture.prefix.expire_at(Instant::now());
        capture.flush_idle_input(&mut captured);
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
        let mut stream = TtyBytePipeline::default();
        assert!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap()
                .is_none()
        );
        assert!(
            matches!(&decoder.mode, DecoderMode::Key(KeyPrefix { bytes, .. }) if bytes == b"\x1b[")
        );

        unread.extend(b"\x1b[?25;2$yF\x1b[1;5Rq");
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
            Some(Event::Key(KeyCode::End.into()))
        );
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
            Some(Event::Key(KeyEvent::new(
                KeyCode::F(3),
                KeyModifiers::CONTROL
            )))
        );
        assert_eq!(
            decoder
                .next_event(&mut unread, &mut false, &mut stream)
                .unwrap(),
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
    fn a_late_reply_detected_by_the_menu_is_drained_during_a_probe() {
        let (mut terminal, mut input) = input_pair();
        terminal.write_all(b"\x1b[\x1bP1$r63;1\"p\x1b").unwrap();
        assert_eq!(input.poll_event(Duration::from_millis(25)).unwrap(), None);
        assert!(input.stream.reply_tail.is_pending());

        terminal.write_all(b"\\D\x1b[?63;4;7c").unwrap();
        let wait = Duration::from_secs(1);
        assert_eq!(
            input
                .read_reply(&Reply::Da1, Instant::now() + wait)
                .unwrap(),
            b"\x1b[?63;4;7c",
        );
        assert_eq!(
            input.poll_event(wait).unwrap(),
            Some(Event::Key(KeyCode::Left.into())),
        );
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
        assert!(input.stream.reply_tail.is_pending());
        assert_eq!(input.unread, [b'x']);

        output.write_all(b"\\q\x1b[?63;4;7c").unwrap();
        let next = input
            .read_reply(&Reply::Da1, Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(next, b"\x1b[?63;4;7c");
        assert_eq!(input.unread, [b'x', b'q']);
    }

    #[test]
    fn overlapping_dcs_and_clipboard_tails_are_drained_before_menu_keys() {
        let dcs = b"\x1bP1$r63;1\"p".as_slice();
        let clipboard = b"\x1b]52;c;clip".as_slice();
        for (buffered, probe, late) in [
            (dcs, clipboard, b"board\x07q\x1b\\j".as_slice()),
            (clipboard, dcs, b"\x1b\\q\x07j"),
        ] {
            let (mut terminal, mut input) = input_pair();
            input.retain_captured_tail(buffered);
            terminal.write_all(probe).unwrap();
            let timeout = Duration::from_millis(50);
            assert!(
                input
                    .read_reply(&Reply::Da1, Instant::now() + timeout)
                    .unwrap()
                    .is_empty()
            );
            assert!(input.stream.reply_tail.is_pending());

            terminal.write_all(late).unwrap();
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char('j').into()))
            );
            assert_eq!(input.poll_event(Duration::ZERO).unwrap(), None);
        }
    }

    #[test]
    fn nested_reply_headers_in_the_same_probe_are_drained_before_menu_keys() {
        for (probe, late) in [
            (
                b"\x1b]52;c;clip\x1bP1$r63;1\"p".as_slice(),
                b"\x1b\\q\x07j".as_slice(),
            ),
            (b"\x1bP1$r63;1\"p\x1b]52;c;clip", b"\x07q\x1b\\j"),
            (b"\x9d52;c;clip\x901$r63;1\"p", b"\x9cq\x07j"),
            (b"\x901$r63;1\"p\x9d52;c;clip", b"\x07q\x9cj"),
            (b"\x1b]52;c;clip\x1bP1$", b"r63;1\"p\x1b\\q\x07j"),
            (b"\x1b]52;c;\xc3\x901$r63;1\"p", b"q\x07j"),
        ] {
            let (mut terminal, mut input) = input_pair();
            terminal.write_all(probe).unwrap();
            let timeout = Duration::from_millis(50);
            assert!(
                input
                    .read_reply(&Reply::Da1, Instant::now() + timeout)
                    .unwrap()
                    .is_empty()
            );
            assert!(input.stream.reply_tail.is_pending());

            terminal.write_all(late).unwrap();
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char('j').into())),
                "probe bytes: {probe:?}",
            );
            assert_eq!(input.poll_event(Duration::ZERO).unwrap(), None);
        }
    }

    #[test]
    fn expected_nested_replies_keep_their_outer_frame_until_it_terminates() {
        for (reply, frame) in [
            (
                Reply::Osc52,
                b"\x1b]52;c;clip\x1bP1$rinner\x1b\\q\x07".as_slice(),
            ),
            (
                Query::CONFORMANCE_LEVEL.reply,
                b"\x1bP1$router\x1b]52;c;clip\x1b\\q\x1b\\".as_slice(),
            ),
        ] {
            let (mut terminal, mut input) = input_pair();
            terminal.write_all(frame).unwrap();
            terminal.write_all(b"j").unwrap();
            assert_eq!(
                input
                    .read_reply(&reply, Instant::now() + Duration::from_secs(1))
                    .unwrap(),
                frame,
            );
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char('j').into())),
            );
            assert_eq!(input.poll_event(Duration::ZERO).unwrap(), None);
        }
    }

    #[test]
    fn timed_out_nested_replies_keep_their_pending_header_and_terminator() {
        for (reply, early, late) in [
            (
                Reply::Osc52,
                b"\x1b]52;c;clip\x1bP1$".as_slice(),
                b"rinner\x1b\\q\x07j".as_slice(),
            ),
            (
                Query::CONFORMANCE_LEVEL.reply,
                b"\x1bP1$router\x1b]52;c;clip\x1b".as_slice(),
                b"\\q\x1b\\j".as_slice(),
            ),
        ] {
            let (mut terminal, mut input) = input_pair();
            terminal.write_all(early).unwrap();
            let is_clipboard = matches!(reply, Reply::Osc52);
            let result = input.read_reply(&reply, Instant::now() + Duration::from_millis(50));
            if is_clipboard {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                assert!(result.unwrap().is_empty());
            }
            assert!(input.stream.reply_tail.is_pending());
            terminal.write_all(late).unwrap();
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char('j').into())),
            );
            assert_eq!(input.poll_event(Duration::ZERO).unwrap(), None);
        }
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
                output.write_all(b"q\x1b]52;c;\x1bP1$r").unwrap();
                output
                    .write_all(&vec![b'A'; CLIPBOARD_REPLY_LIMIT])
                    .unwrap();
                output.write_all(b"\x1b\\q\x07j").unwrap();
            });
            let error = input
                .read_reply(&clipboard, Instant::now() + Duration::from_secs(3))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
            assert_eq!(input.unread, [b'q']);
        });
        for key in ['q', 'j'] {
            assert_eq!(
                input.poll_event(Duration::from_secs(1)).unwrap(),
                Some(Event::Key(KeyCode::Char(key).into())),
            );
        }
        assert_eq!(input.poll_event(Duration::ZERO).unwrap(), None);
    }
}

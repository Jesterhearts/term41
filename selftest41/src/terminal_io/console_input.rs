//! Input and reply framing for consoles that deliver decoded events.

use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use crossterm::event;
use crossterm::event::Event;
use crossterm::event::KeyCode;

use super::reply::CsiReplyScan;
use super::reply::HeaderTiming;
use super::reply::REPLY_RECOVERY_TIMEOUT;
use super::reply::Reply;
use super::reply::ReplyHeaders;
use super::reply::ReplyPrefixBuffer;
use super::reply::ReplyTail;
use super::reply::StringReplyFrame;
use super::reply::StringReplyKind;
use super::reply::incomplete_reply_recovery;
use super::reply::string_reply_header;
use crate::reply_bytes::Utf8Boundary;

#[cfg(not(unix))]
#[derive(Default)]
pub(crate) struct Input {
    pending: VecDeque<Event>,
    replies: ConsoleReplyState,
}

#[cfg(not(unix))]
impl Input {
    pub(super) fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<Option<Event>> {
        Ok(menu_event(self.poll_input(Instant::now() + timeout, &[])?))
    }

    pub(super) fn read_reply(
        &mut self,
        reply: &Reply,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        let Some(mut probe) = ConsoleProbe::start(reply, &mut self.pending, &mut self.replies)
        else {
            return Ok(Vec::new());
        };
        while probe.can_read(deadline) {
            let until = self.replies.tail.wait_until(deadline)?;
            let next = match probe.buffered.next() {
                Some(event) => Some(event),
                None => poll_console(until)?,
            };
            let Some(event) = next else { break };
            if let Some(result) =
                probe.push(event, &mut self.pending, &mut self.replies, deadline)?
            {
                return Ok(result);
            }
        }
        probe.finish(&mut self.pending, &mut self.replies, deadline)
    }

    pub(super) fn poll_demo_input(
        &mut self,
        dcs_replies: &[&[u8]],
    ) -> io::Result<Option<ConsoleInput>> {
        self.poll_input(Instant::now() + Duration::from_secs(1), dcs_replies)
    }

    fn poll_input(
        &mut self,
        deadline: Instant,
        dcs_replies: &[&[u8]],
    ) -> io::Result<Option<ConsoleInput>> {
        loop {
            let until = self.replies.console_wait_until(deadline)?;
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(ConsoleInput::Event(event)));
            }
            let Some(event) = poll_console(until)? else {
                return self.replies.finish_poll(&mut self.pending, deadline);
            };
            if let Some(header) =
                self.replies
                    .push_console_input(event, &mut self.pending, dcs_replies)?
            {
                let bytes = read_console_dcs(header, &mut self.pending, &mut self.replies.tail)?;
                return Ok(Some(ConsoleInput::Dcs(bytes)));
            }
        }
    }
}

#[cfg(not(unix))]
fn poll_console(until: Instant) -> io::Result<Option<Event>> {
    if event::poll(until.saturating_duration_since(Instant::now()))? {
        return event::read().map(Some);
    }
    Ok(None)
}

fn menu_event(input: Option<ConsoleInput>) -> Option<Event> {
    match input {
        Some(ConsoleInput::Event(event)) => Some(event),
        None => None,
        Some(ConsoleInput::Dcs(_)) => unreachable!("the menu does not request DCS replies"),
    }
}

pub(super) enum ConsoleInput {
    Event(Event),
    Dcs(Vec<u8>),
}

#[cfg(not(unix))]
fn read_console_dcs(
    header: Vec<u8>,
    pending: &mut VecDeque<Event>,
    tail: &mut ReplyTail,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + REPLY_RECOVERY_TIMEOUT;
    let mut frame = Some(StringReplyFrame::new(StringReplyKind::Dcs, header));
    let mut bytes = Vec::new();
    while Instant::now() < deadline {
        let Some(event) = poll_console(deadline)? else {
            break;
        };
        if let Some(reply) = push_console_event(tail, &mut frame, event, &mut bytes, pending)? {
            return Ok(reply);
        }
    }
    tail.drain_frame(frame.unwrap());
    Err(incomplete_reply_recovery(StringReplyKind::Dcs))
}

const CONSOLE_ESCAPE_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Default)]
struct ConsoleReplyState {
    tail: ReplyTail,
    console_prefix: ReplyPrefixBuffer<Event>,
}

impl ConsoleReplyState {
    fn console_wait_until(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        self.tail
            .wait_until(self.console_prefix.wait_until(deadline, Instant::now())?)
    }

    fn finish_poll(
        &mut self,
        pending: &mut VecDeque<Event>,
        deadline: Instant,
    ) -> io::Result<Option<ConsoleInput>> {
        self.console_wait_until(deadline)?;
        // A partial DCS header can be ordinary keys.
        pending.extend(self.console_prefix.release_expired(Instant::now()));
        Ok(pending.pop_front().map(ConsoleInput::Event))
    }

    fn push_console_input(
        &mut self,
        event: Event,
        pending: &mut VecDeque<Event>,
        dcs_replies: &[&[u8]],
    ) -> io::Result<Option<Vec<u8>>> {
        if discard_reply_event(&mut self.tail, &event)? {
            return Ok(None);
        }
        Ok(self.retain_console_event(event, pending, dcs_replies))
    }

    fn retain_console_event(
        &mut self,
        event: Event,
        pending: &mut VecDeque<Event>,
        dcs_replies: &[&[u8]],
    ) -> Option<Vec<u8>> {
        // A terminal can answer after the query stops waiting.
        let mut bytes = Vec::new();
        collect_reply_bytes(&mut bytes, &event);
        let step = self.console_prefix.push(
            event,
            &bytes,
            true,
            ReplyHeaders::ClipboardAndDcs,
            HeaderTiming {
                escape: CONSOLE_ESCAPE_TIMEOUT,
                partial: REPLY_RECOVERY_TIMEOUT,
                require_clipboard: true,
            },
            Instant::now(),
        );
        pending.extend(step.released.into_iter().chain(step.input));
        if let Some((kind, header)) = step.reply {
            if kind == StringReplyKind::Dcs
                && dcs_replies.iter().any(|prefix| header.ends_with(prefix))
            {
                return Some(header);
            }
            self.tail.start(kind);
        }
        None
    }
}

struct ConsoleProbe<'a> {
    reply: &'a Reply,
    bytes: Vec<u8>,
    input: Vec<(Range<usize>, Event)>,
    csi: CsiReplyScan,
    utf8: Utf8Boundary,
    frame: Option<StringReplyFrame>,
    buffered: std::vec::IntoIter<Event>,
}

impl<'a> ConsoleProbe<'a> {
    fn start(
        reply: &'a Reply,
        pending: &mut VecDeque<Event>,
        replies: &mut ConsoleReplyState,
    ) -> Option<Self> {
        if matches!(reply, Reply::Osc52)
            && let Some(index) = pending.iter().position(is_clipboard_cancel)
        {
            pending.remove(index);
            return None;
        }
        Some(Self {
            reply,
            bytes: Vec::new(),
            input: Vec::new(),
            csi: CsiReplyScan::default(),
            utf8: Utf8Boundary::default(),
            frame: None,
            buffered: std::mem::take(&mut replies.console_prefix)
                .into_input()
                .into_iter(),
        })
    }

    fn can_read(
        &self,
        deadline: Instant,
    ) -> bool {
        Instant::now() < deadline && self.input.len() < 4096
    }

    fn push(
        &mut self,
        event: Event,
        pending: &mut VecDeque<Event>,
        replies: &mut ConsoleReplyState,
        deadline: Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        if discard_reply_event(&mut replies.tail, &event)? {
            return Ok(None);
        }
        if matches!(self.reply, Reply::Osc52) && is_clipboard_cancel(&event) {
            if let Some(frame) = self.frame.take() {
                replies.tail.drain_frame(frame);
            }
            for (_, event) in self.input.drain(..) {
                let _ = replies.retain_console_event(event, pending, &[]);
            }
            return Ok(Some(Vec::new()));
        }
        if self.frame.is_some() {
            return push_console_event(
                &mut replies.tail,
                &mut self.frame,
                event,
                &mut self.bytes,
                pending,
            );
        }
        let start = self.bytes.len();
        collect_reply_bytes(&mut self.bytes, &event);
        self.input.push((start..self.bytes.len(), event));
        if let Some((kind, len)) = string_reply_header(&self.bytes, Utf8Boundary::default()) {
            let header_start = self.bytes.len() - len;
            pending.extend(self.input.drain(..).filter_map(|(span, event)| {
                (span.is_empty() || span.end <= header_start).then_some(event)
            }));
            let header = self.bytes.split_off(header_start);
            self.bytes.clear();
            self.csi = CsiReplyScan::default();
            self.utf8 = Utf8Boundary::default();
            self.frame = replies.tail.begin_frame(self.reply, kind, header);
            return Ok(None);
        }
        let range = (start..self.bytes.len()).find_map(|index| {
            let continuation = self.utf8.continuation(self.bytes[index]);
            self.csi
                .push(self.reply, &self.bytes[..=index], continuation)
        });
        if let Some(range) = range {
            return self
                .finish_with_reply(pending, replies, deadline, Some(range))
                .map(Some);
        }
        Ok(None)
    }

    fn finish(
        mut self,
        pending: &mut VecDeque<Event>,
        replies: &mut ConsoleReplyState,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        self.finish_with_reply(pending, replies, deadline, None)
    }

    fn finish_with_reply(
        &mut self,
        pending: &mut VecDeque<Event>,
        replies: &mut ConsoleReplyState,
        deadline: Instant,
        range: Option<Range<usize>>,
    ) -> io::Result<Vec<u8>> {
        replies.tail.finish_read(deadline, self.frame.take())?;
        let retained = self.input.drain(..).filter_map(|(span, event)| {
            (span.is_empty()
                || range
                    .as_ref()
                    .is_none_or(|reply| span.end <= reply.start || span.start >= reply.end))
            .then_some(event)
        });
        for event in retained.chain(self.buffered.by_ref()) {
            let _ = replies.retain_console_event(event, pending, &[]);
        }
        Ok(range.map_or_else(Vec::new, |range| self.bytes[range].to_vec()))
    }
}

fn is_clipboard_cancel(event: &Event) -> bool {
    matches!(event, Event::Key(key)
        if key.code == KeyCode::Char('c')
            && key.kind != event::KeyEventKind::Release
            && key.modifiers.contains(event::KeyModifiers::CONTROL))
}

fn discard_reply_event(
    tail: &mut ReplyTail,
    event: &Event,
) -> io::Result<bool> {
    if !tail.is_pending() {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    collect_reply_bytes(&mut bytes, event);
    let remaining = tail.discard(&bytes)?;
    Ok(!bytes.is_empty() && remaining.is_empty())
}

fn collect_reply_bytes(
    bytes: &mut Vec<u8>,
    event: &Event,
) {
    let Event::Key(key) = event else {
        return;
    };
    if key.kind == event::KeyEventKind::Release {
        return;
    }
    match key.code {
        KeyCode::Esc => bytes.push(0x1b),
        KeyCode::Enter => bytes.push(b'\r'),
        KeyCode::Tab => bytes.push(b'\t'),
        KeyCode::Backspace => bytes.push(0x7f),
        KeyCode::Char(ch)
            if ch.is_ascii_alphabetic() && key.modifiers.contains(event::KeyModifiers::CONTROL) =>
        {
            bytes.push(ch as u8 & 0x1f);
        }
        KeyCode::Char(ch @ '\u{0080}'..='\u{009f}') => bytes.push(ch as u8),
        KeyCode::Char(ch) => {
            let mut buf = [0; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        _ => {}
    }
}

fn push_console_event(
    tail: &mut ReplyTail,
    frame: &mut Option<StringReplyFrame>,
    event: Event,
    bytes: &mut Vec<u8>,
    pending: &mut VecDeque<Event>,
) -> io::Result<Option<Vec<u8>>> {
    bytes.clear();
    collect_reply_bytes(bytes, &event);
    if bytes.is_empty() {
        pending.push_back(event);
    }
    tail.collect_frame(frame, bytes)
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEventKind;

    use super::super::demo_capture::DemoEvent;
    use super::super::demo_capture::console_demo_event;
    use super::super::reply::CLIPBOARD_REPLY_LIMIT;
    use super::super::reply::Query;
    use super::*;

    enum ConsoleEvents {
        Scripted(VecDeque<Event>),
        Unexpected,
        WaitForDeadline(Duration),
    }

    impl ConsoleEvents {
        fn next(
            &mut self,
            timeout: Duration,
        ) -> io::Result<Option<Event>> {
            match self {
                Self::Scripted(events) => Ok(events.pop_front()),
                Self::Unexpected => {
                    panic!("queued input should be returned before reading the console")
                }
                Self::WaitForDeadline(max_wait) => {
                    assert!(timeout <= *max_wait);
                    std::thread::sleep(timeout);
                    Ok(None)
                }
            }
        }

        fn scripted(events: impl IntoIterator<Item = Event>) -> Self {
            Self::Scripted(events.into_iter().collect())
        }
    }

    fn next_console_event(
        replies: &mut ConsoleReplyState,
        pending: &mut VecDeque<Event>,
        deadline: Instant,
        events: &mut ConsoleEvents,
    ) -> io::Result<Option<Event>> {
        Ok(menu_event(next_console_input(
            replies,
            pending,
            deadline,
            &[],
            events,
        )?))
    }

    fn read_terminal_reply_from_events(
        reply: &Reply,
        deadline: Instant,
        pending: &mut VecDeque<Event>,
        replies: &mut ConsoleReplyState,
        events: &mut ConsoleEvents,
    ) -> io::Result<Vec<u8>> {
        let Some(mut probe) = ConsoleProbe::start(reply, pending, replies) else {
            return Ok(Vec::new());
        };
        while probe.can_read(deadline) {
            let until = replies.tail.wait_until(deadline)?;
            let next = match probe.buffered.next() {
                Some(event) => Some(event),
                None => events.next(until.saturating_duration_since(Instant::now()))?,
            };
            let Some(event) = next else { break };
            if let Some(result) = probe.push(event, pending, replies, deadline)? {
                return Ok(result);
            }
        }
        probe.finish(pending, replies, deadline)
    }

    fn next_console_input(
        replies: &mut ConsoleReplyState,
        pending: &mut VecDeque<Event>,
        deadline: Instant,
        dcs_replies: &[&[u8]],
        events: &mut ConsoleEvents,
    ) -> io::Result<Option<ConsoleInput>> {
        loop {
            let until = replies.console_wait_until(deadline)?;
            if let Some(event) = pending.pop_front() {
                return Ok(Some(ConsoleInput::Event(event)));
            }
            let event = events.next(until.saturating_duration_since(Instant::now()))?;
            let Some(event) = event else {
                return replies.finish_poll(pending, deadline);
            };
            if let Some(header) = replies.push_console_input(event, pending, dcs_replies)? {
                let bytes = read_scripted_dcs(header, pending, &mut replies.tail, events)?;
                return Ok(Some(ConsoleInput::Dcs(bytes)));
            }
        }
    }

    fn read_scripted_dcs(
        header: Vec<u8>,
        pending: &mut VecDeque<Event>,
        tail: &mut ReplyTail,
        events: &mut ConsoleEvents,
    ) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + REPLY_RECOVERY_TIMEOUT;
        let mut frame = Some(StringReplyFrame::new(StringReplyKind::Dcs, header));
        let mut bytes = Vec::new();
        while Instant::now() < deadline {
            let Some(event) = events.next(deadline.saturating_duration_since(Instant::now()))?
            else {
                break;
            };
            if let Some(reply) = push_console_event(tail, &mut frame, event, &mut bytes, pending)? {
                return Ok(reply);
            }
        }
        tail.drain_frame(frame.unwrap());
        Err(incomplete_reply_recovery(StringReplyKind::Dcs))
    }

    #[cfg(test)]
    fn probe_console(
        reply: Reply,
        events: &mut ConsoleEvents,
    ) -> (Vec<u8>, VecDeque<Event>, ConsoleReplyState) {
        let mut pending = VecDeque::new();
        let mut tail = ConsoleReplyState::default();
        let bytes = read_terminal_reply_from_events(
            &reply,
            Instant::now() + Duration::from_secs(1),
            &mut pending,
            &mut tail,
            events,
        )
        .unwrap();
        (bytes, pending, tail)
    }

    #[cfg(test)]
    fn ctrl_c() -> Event {
        Event::Key(event::KeyEvent::new(
            KeyCode::Char('c'),
            event::KeyModifiers::CONTROL,
        ))
    }

    #[cfg(test)]
    fn console_key(ch: char) -> Event {
        let code = if ch == '\x1b' {
            KeyCode::Esc
        } else {
            KeyCode::Char(ch)
        };
        Event::Key(code.into())
    }

    #[test]
    fn console_reply_preserves_events_inside_a_string_frame() {
        for (reply, header, body) in [
            (Reply::Osc52, "]52;", "c;dA=="),
            (Reply::Dcs(&[b"1$r"]), "P1$r", "63;1\"p"),
        ] {
            let key = |code: KeyCode| Event::Key(code.into());
            let resize = Event::Resize(100, 30);
            let release = Event::Key(event::KeyEvent::new_with_kind(
                KeyCode::Char('x'),
                event::KeyModifiers::NONE,
                KeyEventKind::Release,
            ));
            let before = key(KeyCode::Char('j'));
            let after = key(KeyCode::Char('k'));
            let mut events = ConsoleEvents::scripted(
                [before.clone(), key(KeyCode::Esc)]
                    .into_iter()
                    .chain(header.chars().map(|ch| key(KeyCode::Char(ch))))
                    .chain([resize.clone()])
                    .chain(body.chars().map(|ch| key(KeyCode::Char(ch))))
                    .chain([
                        key(KeyCode::Esc),
                        release.clone(),
                        key(KeyCode::Char('\\')),
                        after.clone(),
                    ]),
            );
            let (result, pending, _) = probe_console(reply, &mut events);

            assert_eq!(result, format!("\x1b{header}{body}\x1b\\").as_bytes());
            assert_eq!(pending, [before, resize, release]);
            assert_eq!(events.next(Duration::ZERO).unwrap(), Some(after));
        }
    }

    #[test]
    fn console_reads_the_entire_expected_nested_reply() {
        for (reply, text) in [
            (Reply::Osc52, "\x1b]52;c;clip\x1bP1$rinner\x1b\\q\x07"),
            (
                Query::CONFORMANCE_LEVEL.reply,
                "\x1bP1$router\x1b]52;c;clip\x1b\\q\x1b\\",
            ),
        ] {
            let mut events = ConsoleEvents::scripted(text.chars().chain(['j']).map(console_key));
            let (bytes, mut pending, mut replies) = probe_console(reply, &mut events);
            assert_eq!(bytes, text.as_bytes());
            assert_eq!(
                next_console_event(
                    &mut replies,
                    &mut pending,
                    Instant::now() + Duration::from_secs(1),
                    &mut events,
                )
                .unwrap(),
                Some(console_key('j')),
            );
            assert!(pending.is_empty());
            assert!(events.next(Duration::ZERO).unwrap().is_none());
        }
    }

    #[test]
    fn oversized_clipboard_event_reply_leaves_only_the_next_key() {
        let outer = "\x1b]52;c;";
        let inner = "\x1bP1$r";
        for (before, after, padding) in [
            (
                outer,
                inner,
                CLIPBOARD_REPLY_LIMIT - outer.len() - inner.len() + 1,
            ),
            (
                "\x1b]52;c;\x1bP1$r",
                "\u{00a0}",
                CLIPBOARD_REPLY_LIMIT - outer.len() - inner.len(),
            ),
        ] {
            let mut events = ConsoleEvents::scripted(
                before
                    .chars()
                    .chain(std::iter::repeat_n('A', padding))
                    .chain(after.chars())
                    .chain("\u{009c}q\x07j".chars())
                    .map(console_key),
            );
            let mut pending = VecDeque::new();
            let mut replies = ConsoleReplyState::default();
            let deadline = Instant::now() + Duration::from_secs(3);
            let error = read_terminal_reply_from_events(
                &Query::CLIPBOARD.reply,
                deadline,
                &mut pending,
                &mut replies,
                &mut events,
            )
            .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
            assert!(replies.tail.is_pending());
            assert_eq!(
                next_console_event(&mut replies, &mut pending, deadline, &mut events).unwrap(),
                Some(console_key('j'))
            );
            assert!(pending.is_empty());
            assert!(events.next(Duration::ZERO).unwrap().is_none());
        }
    }

    #[test]
    fn console_clipboard_query_cancels_on_pending_ctrl_c() {
        let cancel = ctrl_c();
        let before = Event::Paste("\x03".to_owned());
        let after = Event::Key(KeyCode::Up.into());
        let mut pending = VecDeque::from([before.clone(), cancel, after.clone()]);
        let result = read_terminal_reply_from_events(
            &Reply::Osc52,
            Instant::now() + Duration::from_secs(1),
            &mut pending,
            &mut ConsoleReplyState::default(),
            &mut ConsoleEvents::Unexpected,
        )
        .unwrap();
        assert!(result.is_empty());
        assert_eq!(pending, [before, after]);
    }

    #[test]
    fn clipboard_event_cancellation_retains_only_events_outside_the_frame() {
        let cancel = ctrl_c();
        let events = "k\x1b]52;c;dG\x1bP1$r"
            .chars()
            .map(console_key)
            .chain([cancel]);
        let (reply, pending, mut tail) =
            probe_console(Reply::Osc52, &mut ConsoleEvents::scripted(events));
        assert!(reply.is_empty());
        assert_eq!(pending, [console_key('k')]);

        let mut late = ConsoleEvents::scripted("V\x1b\\q\x07j".chars().map(console_key));
        let event = next_console_event(
            &mut tail,
            &mut VecDeque::new(),
            Instant::now() + Duration::from_secs(1),
            &mut late,
        )
        .unwrap();
        assert_eq!(event, Some(console_key('j')));
        assert!(late.next(Duration::ZERO).unwrap().is_none());
    }

    #[test]
    fn console_discards_clipboard_replies_after_the_query_recovery_window() {
        let cancel = ctrl_c();
        let mut replies = [Some(cancel), None].map(|event| {
            let (reply, pending, tail) =
                probe_console(Reply::Osc52, &mut ConsoleEvents::scripted(event));
            assert!(reply.is_empty());
            assert!(pending.is_empty());
            tail
        });
        // Simulate a permission prompt that outlives both the query and its old
        // recovery window.
        std::thread::sleep(REPLY_RECOVERY_TIMEOUT);

        let mut pending = VecDeque::new();
        for (tail, reply) in replies
            .iter_mut()
            .zip(["\x1b]52;c;cg==\x1b\\", "\u{009d}52;c;cQ==\x07"])
        {
            let mut late = ConsoleEvents::scripted(reply.chars().chain(['k']).map(|ch| {
                Event::Key(if ch == '\x1b' {
                    KeyCode::Esc.into()
                } else {
                    KeyCode::Char(ch).into()
                })
            }));
            let deadline = Instant::now() + Duration::from_secs(1);
            assert_eq!(
                next_console_event(tail, &mut pending, deadline, &mut late).unwrap(),
                Some(Event::Key(KeyCode::Char('k').into()))
            );
            assert!(late.next(Duration::ZERO).unwrap().is_none());
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn a_queued_clipboard_header_can_follow_an_expired_console_escape() {
        let escape = Event::Key(KeyCode::Esc.into());
        let mut tail = ConsoleReplyState::default();
        tail.retain_console_event(escape, &mut VecDeque::new(), &[]);
        tail.console_prefix.expire_at(Instant::now());
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut late = ConsoleEvents::scripted(
            "]52;c;cQ==\x07k"
                .chars()
                .map(|ch| Event::Key(KeyCode::Char(ch).into())),
        );
        assert_eq!(
            next_console_event(&mut tail, &mut VecDeque::new(), deadline, &mut late,).unwrap(),
            Some(Event::Key(KeyCode::Char('k').into()))
        );
    }

    #[test]
    fn clipboard_event_timeout_preserves_keys_and_discards_a_split_reply() {
        let key = |code: KeyCode| Event::Key(code.into());
        let events = "j\x1b]".chars().map(console_key);
        let (reply, mut pending, mut tail) =
            probe_console(Reply::Osc52, &mut ConsoleEvents::scripted(events));
        assert!(reply.is_empty());
        assert_eq!(pending, [key(KeyCode::Char('j'))]);

        let mut late = ConsoleEvents::scripted(
            "52;c;cQ=="
                .chars()
                .map(KeyCode::Char)
                .chain([KeyCode::Esc, KeyCode::Char('\\'), KeyCode::Char('k')])
                .map(key),
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            next_console_event(
                &mut tail,
                &mut pending,
                deadline,
                &mut ConsoleEvents::Unexpected
            )
            .unwrap(),
            Some(key(KeyCode::Char('j')))
        );
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, &mut late).unwrap(),
            Some(key(KeyCode::Char('k')))
        );
    }

    #[test]
    fn console_clipboard_recovery_replays_a_nonmatching_prefix() {
        let mut tail = ConsoleReplyState::default();
        let mut pending = VecDeque::new();
        let mut prefix =
            ConsoleEvents::scripted([Event::Key(KeyCode::Esc.into()), Event::Resize(80, 24)]);
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, &mut prefix).unwrap(),
            Some(Event::Resize(80, 24))
        );
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, &mut prefix).unwrap(),
            None
        );

        let key = Event::Key(KeyCode::Char('q').into());
        let mut typed = ConsoleEvents::scripted(Some(key.clone()));
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, &mut typed).unwrap(),
            Some(Event::Key(KeyCode::Esc.into()))
        );
        assert_eq!(
            next_console_event(
                &mut tail,
                &mut pending,
                deadline,
                &mut ConsoleEvents::scripted([])
            )
            .unwrap(),
            Some(key)
        );
    }

    #[test]
    fn console_clipboard_recovery_replays_lone_escape_at_expiry() {
        let mut tail = ConsoleReplyState::default();
        let mut pending = VecDeque::new();
        let escape = Event::Key(KeyCode::Esc.into());
        let mut input = ConsoleEvents::scripted(Some(escape.clone()));
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, &mut input).unwrap(),
            None
        );

        tail.console_prefix.expire_at(Instant::now());
        assert_eq!(
            next_console_event(
                &mut tail,
                &mut pending,
                deadline,
                &mut ConsoleEvents::scripted([])
            )
            .unwrap(),
            Some(escape)
        );
        assert!(!tail.console_prefix.has_prefix());
    }

    #[test]
    fn console_clipboard_tail_expires_even_when_no_further_events_arrive() {
        let window = Duration::from_millis(50);
        let mut tail = ConsoleReplyState::default();
        tail.tail
            .start_until(StringReplyKind::Clipboard, Instant::now() + window);
        let error = next_console_event(
            &mut tail,
            &mut VecDeque::new(),
            Instant::now() + Duration::from_secs(10),
            &mut ConsoleEvents::WaitForDeadline(window),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(tail.tail.discard(b"\x07q").is_err());
    }

    #[test]
    fn console_discards_dcs_replies_that_start_or_finish_after_query_timeout() {
        for header in ["\x1bP1$r", "\u{0090}1$r"] {
            let header: Vec<_> = header.chars().map(console_key).collect();
            for split in 0..header.len() {
                let early = header[..split].iter().cloned();
                let (result, mut pending, mut tail) = probe_console(
                    Query::CONFORMANCE_LEVEL.reply,
                    &mut ConsoleEvents::scripted(early),
                );
                assert!(result.is_empty());
                assert!(pending.is_empty());

                let mut late = ConsoleEvents::scripted(
                    header[split..]
                        .iter()
                        .cloned()
                        .chain("63;1\"pq\x1b\\j".chars().map(console_key)),
                );
                assert_eq!(
                    next_console_event(
                        &mut tail,
                        &mut pending,
                        Instant::now() + Duration::from_secs(1),
                        &mut late,
                    )
                    .unwrap(),
                    Some(console_key('j'))
                );
                assert!(late.next(Duration::ZERO).unwrap().is_none());
            }
        }
    }

    #[test]
    fn console_displays_requested_dcs_replies_in_the_demo_and_suppresses_them_in_the_menu() {
        for (dcs_replies, reply, displayed) in [
            (
                [b"0$r".as_slice(), b"1$r"],
                "\x1bP1$r2 q\x1b\\",
                r"\x1bP1$r2 q\x1b\\",
            ),
            ([b"0$r", b"1$r"], "\u{0090}0$r+q\u{009c}", r"\x900$r+q\x9c"),
            (
                [b"0+r", b"1+r"],
                "\x1bP1+r544E=787465726D\x1b\\",
                r"\x1bP1+r544E=787465726D\x1b\\",
            ),
        ] {
            let mut events = ConsoleEvents::scripted(
                reply
                    .chars()
                    .chain(['q'])
                    .chain(reply.chars())
                    .chain(['j'])
                    .map(console_key),
            );
            let mut tail = ConsoleReplyState::default();
            let mut pending = VecDeque::new();
            let deadline = Instant::now() + Duration::from_secs(1);
            let event = console_demo_event(next_console_input(
                &mut tail,
                &mut pending,
                deadline,
                &dcs_replies,
                &mut events,
            ))
            .unwrap();
            assert!(matches!(event, DemoEvent::Display(chunk) if chunk == displayed));
            let event = console_demo_event(next_console_input(
                &mut tail,
                &mut pending,
                deadline,
                &dcs_replies,
                &mut events,
            ))
            .unwrap();
            assert!(matches!(event, DemoEvent::Quit));
            assert_eq!(
                next_console_event(&mut tail, &mut pending, deadline, &mut events).unwrap(),
                Some(console_key('j'))
            );
            assert!(events.next(Duration::ZERO).unwrap().is_none());
        }
    }

    #[test]
    fn console_replays_ordinary_keys_that_start_like_a_dcs_header() {
        let key = |code: KeyCode| Event::Key(code.into());
        let prefix = [
            key(KeyCode::Esc),
            key(KeyCode::Char('P')),
            key(KeyCode::Char('1')),
        ];
        let deadline = Instant::now() + Duration::from_secs(1);
        for mismatch in [Some(key(KeyCode::Char('q'))), None] {
            let mut tail = ConsoleReplyState::default();
            let mut pending = VecDeque::new();
            let mut events = ConsoleEvents::scripted(prefix.iter().cloned());
            assert_eq!(
                next_console_event(&mut tail, &mut pending, deadline, &mut events).unwrap(),
                None
            );
            tail.console_prefix.expire_at(Instant::now());
            let mut next = ConsoleEvents::scripted(mismatch.clone());
            for expected in prefix.iter().cloned().chain(mismatch) {
                assert_eq!(
                    next_console_event(&mut tail, &mut pending, deadline, &mut next).unwrap(),
                    Some(expected)
                );
            }
            assert!(!tail.console_prefix.has_prefix());
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn console_dcs_timeout_keeps_the_unfinished_reply_out_of_later_events() {
        let events = "\x1bP1$r63;1\"p\x1b".chars().map(console_key);
        let (result, _, mut tail) = probe_console(
            Query::CONFORMANCE_LEVEL.reply,
            &mut ConsoleEvents::scripted(events),
        );
        assert!(result.is_empty());
        assert!(tail.tail.is_pending());

        let mut late = ConsoleEvents::scripted(
            [KeyCode::Char('\\'), KeyCode::Char('q')]
                .into_iter()
                .map(|key| Event::Key(key.into())),
        );
        let event = next_console_event(
            &mut tail,
            &mut VecDeque::new(),
            Instant::now() + Duration::from_secs(1),
            &mut late,
        )
        .unwrap();
        assert_eq!(event, Some(Event::Key(KeyCode::Char('q').into())));
    }

    #[test]
    fn reply_bytes_ignore_key_releases() {
        let mut bytes = Vec::new();
        let code = KeyCode::Char('a');
        let modifiers = event::KeyModifiers::NONE;
        for kind in [event::KeyEventKind::Press, event::KeyEventKind::Release] {
            collect_reply_bytes(
                &mut bytes,
                &Event::Key(event::KeyEvent::new_with_kind(code, modifiers, kind)),
            );
        }
        assert_eq!(bytes, b"a");
    }
}

//! Input and reply framing for consoles that deliver decoded events.

use std::collections::VecDeque;
use std::io;
use std::time::Duration;
use std::time::Instant;

use crossterm::event;
use crossterm::event::Event;
use crossterm::event::KeyCode;

use super::reply::CsiReplyScan;
use super::reply::REPLY_RECOVERY_TIMEOUT;
use super::reply::Reply;
use super::reply::ReplyTail;
use super::reply::StringEnd;
use super::reply::StringReplyFrame;
use super::reply::StringReplyKind;
use super::reply::clipboard_header_prefix;
use super::reply::dcs_header_prefix;
use super::reply::incomplete_reply_recovery;
use super::reply::string_reply_header;
use crate::reply_bytes::Utf8Boundary;

#[cfg(not(unix))]
#[derive(Default)]
pub(super) struct Input {
    pending: VecDeque<Event>,
    replies: ConsoleReplyState,
}

#[cfg(not(unix))]
impl Input {
    pub(super) fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<Option<Event>> {
        next_console_event(
            &mut self.replies,
            &mut self.pending,
            Instant::now() + timeout,
            poll_console,
        )
    }

    pub(super) fn read_reply(
        &mut self,
        reply: &Reply,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        read_terminal_reply_from_events(
            reply,
            deadline,
            &mut self.pending,
            &mut self.replies,
            poll_console,
        )
    }

    pub(super) fn poll_demo_input(
        &mut self,
        dcs_replies: &[&[u8]],
    ) -> io::Result<Option<ConsoleInput>> {
        next_console_input(
            &mut self.replies,
            &mut self.pending,
            Instant::now() + Duration::from_secs(1),
            dcs_replies,
            poll_console,
        )
    }
}

#[cfg(not(unix))]
fn poll_console(timeout: Duration) -> io::Result<Option<Event>> {
    if event::poll(timeout)? {
        event::read().map(Some)
    } else {
        Ok(None)
    }
}

fn next_console_event(
    replies: &mut ConsoleReplyState,
    pending: &mut VecDeque<Event>,
    deadline: Instant,
    next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Option<Event>> {
    match next_console_input(replies, pending, deadline, &[], next_event)? {
        Some(ConsoleInput::Event(event)) => Ok(Some(event)),
        None => Ok(None),
        Some(ConsoleInput::Dcs(_)) => unreachable!("the menu does not request DCS replies"),
    }
}

pub(super) enum ConsoleInput {
    Event(Event),
    Dcs(Vec<u8>),
}

fn next_console_input(
    replies: &mut ConsoleReplyState,
    pending: &mut VecDeque<Event>,
    deadline: Instant,
    dcs_replies: &[&[u8]],
    mut next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Option<ConsoleInput>> {
    loop {
        let until = replies.console_wait_until(deadline)?;
        if let Some(event) = pending.pop_front() {
            return Ok(Some(ConsoleInput::Event(event)));
        }
        let event = next_event(until.saturating_duration_since(Instant::now()))?;
        let Some(event) = event else {
            replies.console_wait_until(deadline)?;
            replies.release_expired_console_prefix(pending);
            return Ok(pending.pop_front().map(ConsoleInput::Event));
        };
        if !discard_reply_event(&mut replies.tail, &event)?
            && let Some(header) = replies.retain_console_event(event, pending, dcs_replies)
        {
            let bytes = read_console_dcs(header, pending, next_event)?;
            return Ok(Some(ConsoleInput::Dcs(bytes)));
        }
    }
}

fn read_console_dcs(
    header: Vec<u8>,
    pending: &mut VecDeque<Event>,
    mut next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + REPLY_RECOVERY_TIMEOUT;
    let mut frame = StringReplyFrame::new(StringReplyKind::Dcs, header);
    let mut bytes = Vec::new();
    while Instant::now() < deadline {
        let Some(event) = next_event(deadline.saturating_duration_since(Instant::now()))? else {
            break;
        };
        if push_console_event(&mut frame, event, &mut bytes, pending) {
            return frame.finish();
        }
    }
    Err(incomplete_reply_recovery(StringReplyKind::Dcs))
}

const CONSOLE_ESCAPE_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Default)]
struct ConsoleReplyState {
    tail: ReplyTail,
    console_prefix: Option<ConsoleReplyPrefix>,
}

struct ConsoleReplyPrefix {
    events: Vec<Event>,
    deadline: Instant,
    clipboard: bool,
}

impl ConsoleReplyState {
    fn console_wait_until(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let Some(prefix) = &self.console_prefix else {
            return self.tail.wait_until(deadline);
        };
        if prefix.clipboard {
            return self
                .tail
                .wait_until_with_clipboard_header(deadline, Some(prefix.deadline));
        }
        self.tail.wait_until(deadline.min(prefix.deadline))
    }

    fn release_expired_console_prefix(
        &mut self,
        pending: &mut VecDeque<Event>,
    ) {
        // Check queued input first. A partial DCS header can be ordinary keys.
        if self
            .console_prefix
            .as_ref()
            .is_some_and(|prefix| !prefix.clipboard && Instant::now() >= prefix.deadline)
        {
            pending.extend(self.console_prefix.take().unwrap().events);
        }
    }

    fn retain_console_event(
        &mut self,
        event: Event,
        pending: &mut VecDeque<Event>,
        dcs_replies: &[&[u8]],
    ) -> Option<Vec<u8>> {
        // A terminal can answer after the query stops waiting.
        let mut bytes = Vec::new();
        if let Some(prefix) = &self.console_prefix {
            for event in &prefix.events {
                collect_reply_bytes(&mut bytes, event);
            }
        }
        let prefix_len = bytes.len();
        collect_reply_bytes(&mut bytes, &event);
        if bytes.len() == prefix_len {
            // Resize events and key releases do not interrupt the reply.
            pending.push_back(event);
            return None;
        }
        if let Some((kind, len)) = string_reply_header(&bytes, Utf8Boundary::default())
            && bytes.len() == len
        {
            self.console_prefix = None;
            if kind == StringReplyKind::Dcs
                && dcs_replies.iter().any(|prefix| bytes.ends_with(prefix))
            {
                return Some(bytes);
            }
            self.tail.start(kind, StringEnd::default());
        } else if clipboard_header_prefix(&bytes) || dcs_header_prefix(&bytes) {
            self.hold_console_prefix(event, &bytes);
        } else {
            // A nonmatching prefix was ordinary input. The last event can
            // still start a new prefix, as with two consecutive Esc events.
            if let Some(prefix) = self.console_prefix.take() {
                pending.extend(prefix.events);
            }
            let bytes = &bytes[prefix_len..];
            if clipboard_header_prefix(bytes) || dcs_header_prefix(bytes) {
                self.hold_console_prefix(event, bytes);
            } else {
                pending.push_back(event);
            }
        }
        None
    }

    fn hold_console_prefix(
        &mut self,
        event: Event,
        bytes: &[u8],
    ) {
        let timeout = if bytes == b"\x1b" {
            CONSOLE_ESCAPE_TIMEOUT
        } else {
            REPLY_RECOVERY_TIMEOUT
        };
        let deadline = Instant::now() + timeout;
        let clipboard = bytes != b"\x1b" && clipboard_header_prefix(bytes);
        let prefix = self
            .console_prefix
            .get_or_insert_with(|| ConsoleReplyPrefix {
                events: Vec::new(),
                deadline,
                clipboard,
            });
        prefix.events.push(event);
        prefix.deadline = deadline;
        prefix.clipboard = clipboard;
    }
}

fn read_terminal_reply_from_events(
    reply: &Reply,
    deadline: Instant,
    pending: &mut VecDeque<Event>,
    replies: &mut ConsoleReplyState,
    mut next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Vec<u8>> {
    if matches!(reply, Reply::Osc52)
        && let Some(index) = pending.iter().position(is_clipboard_cancel)
    {
        pending.remove(index);
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    let mut input = Vec::new();
    let mut csi = CsiReplyScan::default();
    let mut utf8 = Utf8Boundary::default();
    let mut range = None;
    let mut frame = None::<StringReplyFrame>;
    let mut buffered = replies
        .console_prefix
        .take()
        .map_or_else(Vec::new, |prefix| prefix.events)
        .into_iter();
    while Instant::now() < deadline && input.len() < 4096 {
        let until = replies.tail.wait_until(deadline)?;
        let event = match buffered.next() {
            Some(event) => Some(event),
            None => next_event(until.saturating_duration_since(Instant::now()))?,
        };
        let Some(event) = event else {
            break;
        };
        if discard_reply_event(&mut replies.tail, &event)? {
            continue;
        }
        if matches!(reply, Reply::Osc52) && is_clipboard_cancel(&event) {
            if let Some(frame) = frame {
                replies.tail.drain_frame(frame);
            }
            for (_, event) in input {
                let _ = replies.retain_console_event(event, pending, &[]);
            }
            return Ok(Vec::new());
        }
        if let Some(current) = &mut frame {
            if push_console_event(current, event, &mut bytes, pending) {
                return frame.take().unwrap().finish();
            }
            continue;
        }
        let start = bytes.len();
        collect_reply_bytes(&mut bytes, &event);
        input.push((start..bytes.len(), event));
        if let Some((kind, len)) = string_reply_header(&bytes, Utf8Boundary::default()) {
            let header_start = bytes.len() - len;
            pending.extend(input.drain(..).filter_map(|(span, event)| {
                (span.is_empty() || span.end <= header_start).then_some(event)
            }));
            let header = bytes.split_off(header_start);
            bytes.clear();
            csi = CsiReplyScan::default();
            utf8 = Utf8Boundary::default();
            frame = replies.tail.begin_frame(reply, kind, header);
            continue;
        }
        range = (start..bytes.len()).find_map(|index| {
            let continuation = utf8.continuation(bytes[index]);
            csi.push(reply, &bytes[..=index], continuation)
        });
        if range.is_some() {
            break;
        }
    }
    replies.tail.finish_read(deadline, frame)?;
    let retained = input.into_iter().filter_map(|(event_bytes, event)| {
        (event_bytes.is_empty()
            || range.as_ref().is_none_or(|reply| {
                event_bytes.end <= reply.start || event_bytes.start >= reply.end
            }))
        .then_some(event)
    });
    for event in retained.chain(buffered) {
        let _ = replies.retain_console_event(event, pending, &[]);
    }
    Ok(range.map_or_else(Vec::new, |range| bytes[range].to_vec()))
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
    frame: &mut StringReplyFrame,
    event: Event,
    bytes: &mut Vec<u8>,
    pending: &mut VecDeque<Event>,
) -> bool {
    bytes.clear();
    collect_reply_bytes(bytes, &event);
    if bytes.is_empty() {
        pending.push_back(event);
    }
    bytes.iter().any(|&byte| frame.push(byte))
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEventKind;

    use super::super::demo_capture::DemoEvent;
    use super::super::demo_capture::console_demo_event;
    use super::super::reply::CLIPBOARD_REPLY_LIMIT;
    use super::super::reply::Query;
    use super::*;

    #[cfg(test)]
    fn probe_console(
        reply: Reply,
        events: impl IntoIterator<Item = Event>,
    ) -> (Vec<u8>, VecDeque<Event>, ConsoleReplyState) {
        let mut pending = VecDeque::new();
        let mut tail = ConsoleReplyState::default();
        let mut events = events.into_iter();
        let bytes = read_terminal_reply_from_events(
            &reply,
            Instant::now() + Duration::from_secs(1),
            &mut pending,
            &mut tail,
            |_| Ok(events.next()),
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
            let mut events = [before.clone(), key(KeyCode::Esc)]
                .into_iter()
                .chain(header.chars().map(|ch| key(KeyCode::Char(ch))))
                .chain([resize.clone()])
                .chain(body.chars().map(|ch| key(KeyCode::Char(ch))))
                .chain([
                    key(KeyCode::Esc),
                    release.clone(),
                    key(KeyCode::Char('\\')),
                    after.clone(),
                ]);
            let (result, pending, _) = probe_console(reply, &mut events);

            assert_eq!(result, format!("\x1b{header}{body}\x1b\\").as_bytes());
            assert_eq!(pending, [before, resize, release]);
            assert_eq!(events.next(), Some(after));
        }
    }

    #[test]
    fn oversized_clipboard_event_reply_leaves_only_the_next_key() {
        let tail = [KeyCode::Esc, KeyCode::Char('\\'), KeyCode::Char('k')];
        let mut events = [KeyCode::Esc]
            .into_iter()
            .chain("]52;c;".chars().map(KeyCode::Char))
            .chain(std::iter::repeat_n(
                KeyCode::Char('A'),
                CLIPBOARD_REPLY_LIMIT,
            ))
            .chain(tail)
            .map(|key| Event::Key(key.into()));
        let mut pending = VecDeque::new();
        let reply = Query::CLIPBOARD.reply;
        let error = read_terminal_reply_from_events(
            &reply,
            Instant::now() + Duration::from_secs(3),
            &mut pending,
            &mut ConsoleReplyState::default(),
            |_| Ok(events.next()),
        )
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert!(pending.is_empty());
        assert_eq!(events.next(), Some(Event::Key(KeyCode::Char('k').into())));
        assert!(events.next().is_none());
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
            |_| panic!("queued cancellation must be handled before reading events"),
        )
        .unwrap();
        assert!(result.is_empty());
        assert_eq!(pending, [before, after]);
    }

    #[test]
    fn clipboard_event_cancellation_retains_only_events_outside_the_frame() {
        let cancel = ctrl_c();
        let events = [KeyCode::Char('j'), KeyCode::Esc]
            .into_iter()
            .chain("]52;c;dG".chars().map(KeyCode::Char))
            .map(|key| Event::Key(key.into()))
            .chain([cancel]);
        let (reply, pending, mut tail) = probe_console(Reply::Osc52, events);
        assert!(reply.is_empty());
        assert_eq!(pending, [Event::Key(KeyCode::Char('j').into())]);

        let mut late = [
            KeyCode::Char('V'),
            KeyCode::Esc,
            KeyCode::Char('\\'),
            KeyCode::Char('q'),
        ]
        .into_iter()
        .map(|key| Event::Key(key.into()));
        let event = next_console_event(
            &mut tail,
            &mut VecDeque::new(),
            Instant::now() + Duration::from_secs(1),
            |_| Ok(late.next()),
        )
        .unwrap();
        assert_eq!(event, Some(Event::Key(KeyCode::Char('q').into())));
    }

    #[test]
    fn console_discards_clipboard_replies_after_the_query_recovery_window() {
        let cancel = ctrl_c();
        let mut replies = [Some(cancel), None].map(|event| {
            let (reply, pending, tail) = probe_console(Reply::Osc52, event);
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
            let mut late = reply.chars().chain(['k']).map(|ch| {
                Event::Key(if ch == '\x1b' {
                    KeyCode::Esc.into()
                } else {
                    KeyCode::Char(ch).into()
                })
            });
            let deadline = Instant::now() + Duration::from_secs(1);
            assert_eq!(
                next_console_event(tail, &mut pending, deadline, |_| Ok(late.next())).unwrap(),
                Some(Event::Key(KeyCode::Char('k').into()))
            );
            assert!(late.next().is_none());
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn a_queued_clipboard_header_can_follow_an_expired_console_escape() {
        let escape = Event::Key(KeyCode::Esc.into());
        let mut tail = ConsoleReplyState {
            console_prefix: Some(ConsoleReplyPrefix {
                events: vec![escape],
                deadline: Instant::now(),
                clipboard: false,
            }),
            ..ConsoleReplyState::default()
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut late = "]52;c;cQ==\x07k"
            .chars()
            .map(|ch| Event::Key(KeyCode::Char(ch).into()));
        assert_eq!(
            next_console_event(&mut tail, &mut VecDeque::new(), deadline, |_| Ok(
                late.next()
            ),)
            .unwrap(),
            Some(Event::Key(KeyCode::Char('k').into()))
        );
    }

    #[test]
    fn clipboard_event_timeout_preserves_keys_and_discards_a_split_reply() {
        let key = |code: KeyCode| Event::Key(code.into());
        let events = "j\x1b]".chars().map(console_key);
        let (reply, mut pending, mut tail) = probe_console(Reply::Osc52, events);
        assert!(reply.is_empty());
        assert_eq!(pending, [key(KeyCode::Char('j'))]);

        let mut late = "52;c;cQ=="
            .chars()
            .map(KeyCode::Char)
            .chain([KeyCode::Esc, KeyCode::Char('\\'), KeyCode::Char('k')])
            .map(key);
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| unreachable!()).unwrap(),
            Some(key(KeyCode::Char('j')))
        );
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(late.next())).unwrap(),
            Some(key(KeyCode::Char('k')))
        );
    }

    #[test]
    fn console_clipboard_recovery_replays_a_nonmatching_prefix() {
        let mut tail = ConsoleReplyState::default();
        let mut pending = VecDeque::new();
        let mut prefix = [Event::Key(KeyCode::Esc.into()), Event::Resize(80, 24)].into_iter();
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(prefix.next())).unwrap(),
            Some(Event::Resize(80, 24))
        );
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(prefix.next())).unwrap(),
            None
        );

        let key = Event::Key(KeyCode::Char('q').into());
        let mut typed = Some(key.clone());
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(typed.take())).unwrap(),
            Some(Event::Key(KeyCode::Esc.into()))
        );
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(None)).unwrap(),
            Some(key)
        );
    }

    #[test]
    fn console_clipboard_recovery_replays_lone_escape_at_expiry() {
        let mut tail = ConsoleReplyState::default();
        let mut pending = VecDeque::new();
        let escape = Event::Key(KeyCode::Esc.into());
        let mut input = Some(escape.clone());
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(input.take())).unwrap(),
            None
        );

        tail.console_prefix.as_mut().unwrap().deadline = Instant::now();
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(None)).unwrap(),
            Some(escape)
        );
        assert!(tail.console_prefix.is_none());
    }

    #[test]
    fn console_clipboard_tail_expires_even_when_no_further_events_arrive() {
        let window = Duration::from_millis(50);
        let mut tail = ConsoleReplyState::default();
        tail.tail.start_until(
            StringReplyKind::Clipboard,
            StringEnd::default(),
            Instant::now() + window,
        );
        let error = next_console_event(
            &mut tail,
            &mut VecDeque::new(),
            Instant::now() + Duration::from_secs(10),
            |remaining| {
                assert!(remaining <= window);
                std::thread::sleep(remaining);
                Ok(None)
            },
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
                let (result, mut pending, mut tail) =
                    probe_console(Query::CONFORMANCE_LEVEL.reply, early);
                assert!(result.is_empty());
                assert!(pending.is_empty());

                let mut late = header[split..]
                    .iter()
                    .cloned()
                    .chain("63;1\"pq\x1b\\j".chars().map(console_key));
                assert_eq!(
                    next_console_event(
                        &mut tail,
                        &mut pending,
                        Instant::now() + Duration::from_secs(1),
                        |_| Ok(late.next()),
                    )
                    .unwrap(),
                    Some(console_key('j'))
                );
                assert!(late.next().is_none());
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
            let mut events = reply
                .chars()
                .chain(['q'])
                .chain(reply.chars())
                .chain(['j'])
                .map(console_key);
            let mut tail = ConsoleReplyState::default();
            let mut pending = VecDeque::new();
            let deadline = Instant::now() + Duration::from_secs(1);
            let event = console_demo_event(next_console_input(
                &mut tail,
                &mut pending,
                deadline,
                &dcs_replies,
                |_| Ok(events.next()),
            ))
            .unwrap();
            assert!(matches!(event, DemoEvent::Display(chunk) if chunk == displayed));
            let event = console_demo_event(next_console_input(
                &mut tail,
                &mut pending,
                deadline,
                &dcs_replies,
                |_| Ok(events.next()),
            ))
            .unwrap();
            assert!(matches!(event, DemoEvent::Quit));
            assert_eq!(
                next_console_event(&mut tail, &mut pending, deadline, |_| Ok(events.next()))
                    .unwrap(),
                Some(console_key('j'))
            );
            assert!(events.next().is_none());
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
            let mut events = prefix.iter().cloned();
            assert_eq!(
                next_console_event(&mut tail, &mut pending, deadline, |_| Ok(events.next()))
                    .unwrap(),
                None
            );
            tail.console_prefix.as_mut().unwrap().deadline = Instant::now();
            let mut next = mismatch.clone();
            for expected in prefix.iter().cloned().chain(mismatch) {
                assert_eq!(
                    next_console_event(&mut tail, &mut pending, deadline, |_| Ok(next.take()))
                        .unwrap(),
                    Some(expected)
                );
            }
            assert!(tail.console_prefix.is_none());
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn console_dcs_timeout_keeps_the_unfinished_reply_out_of_later_events() {
        let events = "\x1bP1$r63;1\"p\x1b".chars().map(console_key);
        let (result, _, mut tail) = probe_console(Query::CONFORMANCE_LEVEL.reply, events);
        assert!(result.is_empty());
        assert!(tail.tail.is_pending());

        let mut late = [KeyCode::Char('\\'), KeyCode::Char('q')]
            .into_iter()
            .map(|key| Event::Key(key.into()));
        let event = next_console_event(
            &mut tail,
            &mut VecDeque::new(),
            Instant::now() + Duration::from_secs(1),
            |_| Ok(late.next()),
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

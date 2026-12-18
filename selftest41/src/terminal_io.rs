#[cfg(unix)]
mod unix_input;

use std::collections::VecDeque;
use std::io;
use std::io::Stdout;
use std::io::Write;
use std::ops::Range;
#[cfg(all(unix, test))]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::fd::BorrowedFd;
use std::time::Duration;
use std::time::Instant;

use crossterm::cursor;
#[cfg(any(not(unix), test))]
use crossterm::event;
#[cfg(unix)]
use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableMouseCapture;
#[cfg(unix)]
use crossterm::event::EnableBracketedPaste;
use crossterm::event::EnableMouseCapture;
use crossterm::event::Event;
#[cfg(any(not(unix), test))]
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::MouseEventKind;
use crossterm::execute;
use crossterm::terminal;
use crossterm::terminal::EnterAlternateScreen;
use crossterm::terminal::LeaveAlternateScreen;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
#[cfg(unix)]
use unix_input::Input;
#[cfg(unix)]
use unix_input::read_tty;

use crate::capabilities;
use crate::capabilities::CapabilityReport;
use crate::demo;
use crate::demo::DemoId;
use crate::reply_bytes::Utf8Boundary;

pub struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    _restore: RestoreTerminal,
    input: Input,
}

struct RestoreTerminal;

#[cfg(not(unix))]
#[derive(Default)]
struct Input {
    pending: VecDeque<Event>,
    reply_tail: ReplyTail,
}

#[cfg(not(unix))]
impl Input {
    fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<Option<Event>> {
        next_console_event(
            &mut self.reply_tail,
            &mut self.pending,
            Instant::now() + timeout,
            poll_console,
        )
    }

    fn read_reply(
        &mut self,
        reply: &Reply,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        read_terminal_reply_from_events(
            reply,
            deadline,
            &mut self.pending,
            &mut self.reply_tail,
            poll_console,
        )
    }

    fn poll_demo_event(
        &mut self,
        dcs_replies: &[&[u8]],
    ) -> io::Result<DemoEvent> {
        console_demo_event(next_console_input(
            &mut self.reply_tail,
            &mut self.pending,
            Instant::now() + Duration::from_secs(1),
            dcs_replies,
            poll_console,
        ))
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

#[cfg(any(not(unix), test))]
fn next_console_event(
    reply_tail: &mut ReplyTail,
    pending: &mut VecDeque<Event>,
    deadline: Instant,
    next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Option<Event>> {
    match next_console_input(reply_tail, pending, deadline, &[], next_event)? {
        Some(ConsoleInput::Event(event)) => Ok(Some(event)),
        None => Ok(None),
        Some(ConsoleInput::Dcs(_)) => unreachable!("the menu does not request DCS replies"),
    }
}

#[cfg(any(not(unix), test))]
enum ConsoleInput {
    Event(Event),
    Dcs(Vec<u8>),
}

#[cfg(any(not(unix), test))]
fn next_console_input(
    reply_tail: &mut ReplyTail,
    pending: &mut VecDeque<Event>,
    deadline: Instant,
    dcs_replies: &[&[u8]],
    mut next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Option<ConsoleInput>> {
    loop {
        let until = reply_tail.console_wait_until(deadline)?;
        if let Some(event) = pending.pop_front() {
            return Ok(Some(ConsoleInput::Event(event)));
        }
        let event = next_event(until.saturating_duration_since(Instant::now()))?;
        let Some(event) = event else {
            reply_tail.console_wait_until(deadline)?;
            reply_tail.release_expired_console_prefix(pending);
            return Ok(pending.pop_front().map(ConsoleInput::Event));
        };
        if !discard_reply_event(reply_tail, &event)?
            && let Some(header) = reply_tail.retain_console_event(event, pending, dcs_replies)
        {
            let bytes = read_console_dcs(header, pending, next_event)?;
            return Ok(Some(ConsoleInput::Dcs(bytes)));
        }
    }
}

#[cfg(any(not(unix), test))]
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
        if frame.push_console_event(event, &mut bytes, pending) {
            return frame.finish();
        }
    }
    Err(incomplete_reply_recovery(StringReplyKind::Dcs))
}

struct RestoreDemoModes {
    reset: Option<&'static str>,
    mouse: bool,
}

impl RestoreDemoModes {
    fn restore(&mut self) -> io::Result<()> {
        let Some(reset) = self.reset else {
            return Ok(());
        };
        let mut out = io::stdout().lock();
        let mouse_result = if self.mouse {
            execute!(out, DisableMouseCapture)
        } else {
            Ok(())
        };
        let mode_result = out.write_all(reset.as_bytes()).and_then(|()| out.flush());
        mouse_result.and(mode_result)?;
        self.reset = None;
        Ok(())
    }
}

impl Drop for RestoreDemoModes {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        #[cfg(unix)]
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = execute!(
            io::stdout(),
            cursor::Show,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
}

impl TerminalSession {
    pub fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let restore = RestoreTerminal;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            cursor::Hide
        )?;
        #[cfg(unix)]
        execute!(stdout, EnableBracketedPaste)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        #[cfg(unix)]
        let input = Input::new()?;
        #[cfg(not(unix))]
        let input = Input::default();
        Ok(Self {
            terminal,
            _restore: restore,
            input,
        })
    }

    pub fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<Stdout>> {
        &mut self.terminal
    }

    pub fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<Option<Event>> {
        self.input.poll_event(timeout)
    }

    pub fn probe_capabilities(&mut self) -> io::Result<CapabilityReport> {
        let out = self.terminal.backend_mut();
        write!(out, "\x1b[c")?;
        out.flush()?;
        let deadline = Instant::now() + Duration::from_millis(250);
        let reply = self.input.read_reply(&Reply::Da1, deadline)?;
        Ok(capabilities::parse_da1_reply(&reply).unwrap_or_else(capabilities::fallback_report))
    }

    pub fn run_demo(
        &mut self,
        selected: &demo::Demo,
        capabilities: &CapabilityReport,
        disposable: bool,
    ) -> io::Result<()> {
        let demo_id = selected.id;
        if demo_id == DemoId::PasteFocus {
            return self.run_paste_focus_demo();
        }
        if demo_id == DemoId::MouseReporting {
            return self.run_mouse_reporting_demo();
        }
        let uses_primary = matches!(
            demo_id,
            DemoId::ResetReports
                | DemoId::SixelLifecycle
                | DemoId::HyperlinkLifecycle
                | DemoId::AltScreen
                | DemoId::ShellMarks
        );
        // These demos can alter settings that survive an alternate screen
        // or cover portions of the primary screen.
        let uses_disposable = uses_primary
            || matches!(
                demo_id,
                DemoId::Tabs
                    | DemoId::Grid
                    | DemoId::Geometry
                    | DemoId::ClipboardWrite
                    | DemoId::Colors
                    | DemoId::Graphics
                    | DemoId::Animation
                    | DemoId::InlineImages
                    | DemoId::Media
                    | DemoId::Live(demo::Live {
                        disposable: true,
                        ..
                    })
                    | DemoId::OscShell
                    | DemoId::Drcs
                    | DemoId::Macros
                    | DemoId::Charset
                    | DemoId::CursorMarginsEdit
                    | DemoId::Vt525Color
                    | DemoId::StatusLine
                    | DemoId::PageMemory
                    | DemoId::Vt52
            );
        self.suspend_tui(uses_primary && disposable)?;
        let reset = uses_disposable && disposable;
        let mut restore = RestoreDemoModes {
            reset: None,
            mouse: false,
        };
        {
            let out = self.terminal.backend_mut();
            if uses_disposable && !disposable {
                demo::clear_visible_screen(out)?;
                write!(
                    out,
                    "Run selftest41 --disposable-terminal in a fresh terminal for this \
                     demo.\r\nPress any key to return."
                )?;
                out.flush()?;
            } else if let DemoId::Live(live) = demo_id {
                let render = |out: &mut CrosstermBackend<Stdout>, chunks: &[String]| {
                    demo::clear_visible_screen(out)?;
                    write!(
                        out,
                        "\x1b[1m{}\x1b[0m\r\n{}\r\n{}\r\nPress q to return. Recent {}:\r\n\r\n",
                        selected.title,
                        selected.summary,
                        selected.detail,
                        demo::INPUT_CAPTURE_KIND
                    )?;
                    for chunk in chunks {
                        write!(out, "{chunk}\r\n")?;
                    }
                    Ok(())
                };
                render(out, &[])?;
                restore.reset = Some(live.restore);
                out.write_all(live.setup.as_bytes())?;
                out.flush()?;
                capture_demo_input(
                    out,
                    &mut self.input,
                    render,
                    #[cfg(unix)]
                    live.utf8_mouse(),
                    #[cfg(not(unix))]
                    live_dcs_replies(live.id),
                )?;
                restore.restore()?;
                return self.resume_tui(reset);
            } else {
                let size = terminal::size()?;
                let input = &mut self.input;
                let mut read_reply = |request: &[u8], timeout| {
                    input.read_reply(&Reply::for_request(request)?, Instant::now() + timeout)
                };
                restore.reset = match demo_id {
                    DemoId::Sync => Some("\x1b[?2026l"),
                    DemoId::Progress => Some("\x1b]9;4;0\x07\x1b]7501;state=clear:id=selftest\x07"),
                    DemoId::ShellMarks => Some(concat!(
                        "\x1b]1337;SetUserVar=selftest41\x07\x1b]1337;CurrentDir=\x07",
                        "\x1b[23;0t\x1bc"
                    )),
                    _ => reset.then_some("\x1bc"),
                };
                demo::run_demo(out, demo_id, capabilities, size, &mut read_reply)?;
            }
        }
        loop {
            match self.poll_event(Duration::from_secs(1))? {
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press => break,
                Some(Event::Mouse(mouse)) if matches!(mouse.kind, MouseEventKind::Down(_)) => break,
                _ => {}
            }
        }
        restore.restore()?;
        self.resume_tui(reset)
    }

    fn run_paste_focus_demo(&mut self) -> io::Result<()> {
        self.suspend_tui(false)?;
        let mut restore = RestoreDemoModes {
            reset: None,
            mouse: false,
        };
        {
            let out = self.terminal.backend_mut();
            render_paste_focus_demo(out, &[])?;
            write!(out, "\x1b[?1004;2004s")?;
            restore.reset = Some("\x1b[?2004l\x1b[?1004l\x1b[?1004;2004r");
            write!(out, "\x1b[?1004h\x1b[?2004h")?;
            out.flush()?;
        }

        capture_demo_input(
            self.terminal.backend_mut(),
            &mut self.input,
            render_paste_focus_demo,
            #[cfg(unix)]
            false,
            #[cfg(not(unix))]
            &[],
        )?;

        restore.restore()?;
        self.resume_tui(false)
    }

    fn run_mouse_reporting_demo(&mut self) -> io::Result<()> {
        self.suspend_tui(false)?;
        let mut restore = RestoreDemoModes {
            reset: None,
            mouse: cfg!(not(unix)),
        };
        {
            let out = self.terminal.backend_mut();
            render_mouse_reporting_demo(out, &[])?;
            write!(out, "\x1b[?1003;1006;2004s")?;
            restore.reset = Some("\x1b[?2004l\x1b[?1006l\x1b[?1003l\x1b[?1003;1006;2004r");
            #[cfg(not(unix))]
            execute!(out, EnableMouseCapture)?;
            write!(out, "\x1b[?1003h\x1b[?1006h\x1b[?2004h")?;
            out.flush()?;
        }

        capture_demo_input(
            self.terminal.backend_mut(),
            &mut self.input,
            render_mouse_reporting_demo,
            #[cfg(unix)]
            false,
            #[cfg(not(unix))]
            &[],
        )?;

        restore.restore()?;
        self.resume_tui(false)
    }

    fn suspend_tui(
        &mut self,
        uses_primary: bool,
    ) -> io::Result<()> {
        let out = self.terminal.backend_mut();
        execute!(out, DisableMouseCapture, cursor::Show)?;
        if uses_primary {
            execute!(out, LeaveAlternateScreen)?;
        }
        Ok(())
    }

    fn resume_tui(
        &mut self,
        uses_primary: bool,
    ) -> io::Result<()> {
        let out = self.terminal.backend_mut();
        if uses_primary {
            execute!(out, EnterAlternateScreen)?;
        }
        execute!(out, EnableMouseCapture, cursor::Hide)?;
        // A demo can reset terminal modes before returning to the menu.
        #[cfg(unix)]
        execute!(out, EnableBracketedPaste)?;
        // Fullscreen resize also clears the viewport and resets the diff
        // buffer, without asking the terminal for its cursor position.
        let size = self.terminal.size()?;
        self.terminal.resize(size.into())
    }
}

enum Reply {
    Da1,
    CursorPosition,
    Csi {
        prefix: Vec<u8>,
        suffix: &'static [u8],
    },
    Dcs(&'static [&'static [u8]]),
    Osc52,
}

const CLIPBOARD_REPLY_LIMIT: usize = 64 * 1024;
const REPLY_RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(any(not(unix), test))]
const CONSOLE_ESCAPE_TIMEOUT: Duration = Duration::from_millis(50);
const CLIPBOARD_HEADER: &[u8] = b"\x1b]52;";
const CLIPBOARD_REPLY_HEADERS: &[&[u8]] = &[CLIPBOARD_HEADER, b"\x9d52;"];
const DECRQSS_REPLIES: &[&[u8]] = &[b"0$r", b"1$r"];
const DCS_REPLY_PREFIXES: &[&[u8]] = &[
    b"0$r", b"1$r", b"1$u", b"2$u", b"1$s", b"2$s", b"0+r", b"1+r",
];
const DCS_INTRODUCERS: &[&[u8]] = &[b"\x1bP", b"\x90"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringReplyKind {
    Clipboard,
    Dcs,
}

impl StringReplyKind {
    fn ends(
        self,
        end: &mut StringEnd,
        byte: u8,
    ) -> bool {
        end.push(byte, self == Self::Clipboard)
            || (self == Self::Dcs && matches!(byte, 0x18 | 0x1a))
    }
}

#[derive(Default)]
struct StringEnd {
    escaped: bool,
    utf8: Utf8Boundary,
}

impl StringEnd {
    fn push(
        &mut self,
        byte: u8,
        allow_bell: bool,
    ) -> bool {
        let continuation = self.utf8.continuation(byte);
        let finished = (byte == 0x9c && !continuation)
            || (self.escaped && byte == b'\\')
            || (allow_bell && byte == 7);
        self.escaped = byte == 0x1b;
        finished
    }
}

#[derive(Default)]
struct ReplyTail {
    pending: Option<(StringReplyKind, StringEnd, Instant)>,
    #[cfg(unix)]
    clipboard_reply_outstanding: bool,
    #[cfg(any(not(unix), test))]
    console_prefix: Option<ConsoleReplyPrefix>,
}

#[cfg(any(not(unix), test))]
struct ConsoleReplyPrefix {
    events: Vec<Event>,
    deadline: Instant,
    clipboard: bool,
}

impl ReplyTail {
    fn recover_clipboard(
        &mut self,
        frame: Option<StringReplyFrame>,
    ) {
        match frame {
            Some(frame) => self.start(frame.kind, frame.end),
            #[cfg(unix)]
            None => self.clipboard_reply_outstanding = true,
            #[cfg(not(unix))]
            None => {}
        }
    }

    fn start(
        &mut self,
        kind: StringReplyKind,
        end: StringEnd,
    ) {
        #[cfg(unix)]
        if kind == StringReplyKind::Clipboard {
            self.clipboard_reply_outstanding = false;
        }
        self.pending = Some((kind, end, Instant::now() + REPLY_RECOVERY_TIMEOUT));
    }

    fn begin_frame(
        &mut self,
        reply: &Reply,
        kind: StringReplyKind,
        header: Vec<u8>,
    ) -> Option<StringReplyFrame> {
        if !reply.expects_string(kind, &header) {
            self.start(kind, StringEnd::default());
            return None;
        }
        #[cfg(unix)]
        if kind == StringReplyKind::Clipboard {
            self.clipboard_reply_outstanding = false;
        }
        Some(StringReplyFrame::new(kind, header))
    }

    fn finish_read(
        &mut self,
        reply: &Reply,
        deadline: Instant,
        frame: Option<StringReplyFrame>,
    ) -> io::Result<()> {
        self.wait_until(deadline)?;
        if let Some(frame) = frame {
            if frame.kind == StringReplyKind::Clipboard {
                return Err(incomplete_clipboard_reply());
            }
            self.start(frame.kind, frame.end);
        } else if matches!(reply, Reply::Osc52) {
            self.recover_clipboard(None);
        }
        Ok(())
    }

    fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn wait_until(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let Some((kind, _, tail_deadline)) = self.pending else {
            return Ok(deadline);
        };
        if Instant::now() >= tail_deadline {
            return Err(incomplete_reply_recovery(kind));
        }
        Ok(deadline.min(tail_deadline))
    }

    fn wait_until_with_clipboard_header(
        &self,
        deadline: Instant,
        header_deadline: Option<Instant>,
    ) -> io::Result<Instant> {
        let Some(header_deadline) = header_deadline else {
            return self.wait_until(deadline);
        };
        if Instant::now() >= header_deadline {
            return Err(incomplete_reply_recovery(StringReplyKind::Clipboard));
        }
        self.wait_until(deadline.min(header_deadline))
    }

    fn discard<'a>(
        &mut self,
        bytes: &'a [u8],
    ) -> io::Result<&'a [u8]> {
        self.wait_until(Instant::now())?;
        let Some((kind, end, _)) = &mut self.pending else {
            return Ok(bytes);
        };
        if let Some(index) = bytes.iter().position(|&byte| kind.ends(end, byte)) {
            self.pending = None;
            Ok(&bytes[index + 1..])
        } else {
            Ok(&[])
        }
    }

    #[cfg(any(not(unix), test))]
    fn console_wait_until(
        &self,
        deadline: Instant,
    ) -> io::Result<Instant> {
        let Some(prefix) = &self.console_prefix else {
            return self.wait_until(deadline);
        };
        if prefix.clipboard {
            return self.wait_until_with_clipboard_header(deadline, Some(prefix.deadline));
        }
        self.wait_until(deadline.min(prefix.deadline))
    }

    #[cfg(any(not(unix), test))]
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

    #[cfg(any(not(unix), test))]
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
            self.start(kind, StringEnd::default());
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

    #[cfg(any(not(unix), test))]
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

fn clipboard_header_prefix(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && CLIPBOARD_REPLY_HEADERS
            .iter()
            .any(|header| header.starts_with(bytes))
}

fn dcs_header_prefix(bytes: &[u8]) -> bool {
    DCS_INTRODUCERS.iter().any(|introducer| {
        introducer.starts_with(bytes)
            || bytes.strip_prefix(*introducer).is_some_and(|body| {
                DCS_REPLY_PREFIXES
                    .iter()
                    .any(|prefix| prefix.starts_with(body))
            })
    })
}

fn incomplete_reply_recovery(kind: StringReplyKind) -> io::Error {
    let name = match kind {
        StringReplyKind::Clipboard => "OSC 52 clipboard",
        StringReplyKind::Dcs => "DCS",
    };
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "{name} reply did not terminate; restart selftest41 after the terminal finishes \
             sending it"
        ),
    )
}

fn string_reply_header(
    bytes: &[u8],
    utf8: Utf8Boundary,
) -> Option<(StringReplyKind, usize)> {
    for &header in CLIPBOARD_REPLY_HEADERS {
        if bytes.ends_with(header)
            && (header[0] == 0x1b || !utf8.continuation_at(bytes, bytes.len() - header.len()))
        {
            return Some((StringReplyKind::Clipboard, header.len()));
        }
    }
    for prefix in DCS_REPLY_PREFIXES {
        if let Some(lead) = bytes.strip_suffix(*prefix) {
            for &introducer in DCS_INTRODUCERS {
                if lead.ends_with(introducer)
                    && (introducer[0] == 0x1b
                        || !utf8.continuation_at(lead, lead.len() - introducer.len()))
                {
                    return Some((StringReplyKind::Dcs, introducer.len() + prefix.len()));
                }
            }
        }
    }
    None
}

struct StringReplyFrame {
    bytes: Vec<u8>,
    kind: StringReplyKind,
    end: StringEnd,
    truncated: bool,
}

impl StringReplyFrame {
    fn new(
        kind: StringReplyKind,
        header: Vec<u8>,
    ) -> Self {
        Self {
            bytes: header,
            kind,
            end: StringEnd::default(),
            truncated: false,
        }
    }

    fn push(
        &mut self,
        byte: u8,
    ) -> bool {
        if self.bytes.len() < CLIPBOARD_REPLY_LIMIT {
            self.bytes.push(byte);
        } else {
            self.truncated = true;
        }
        self.kind.ends(&mut self.end, byte)
    }

    #[cfg(any(not(unix), test))]
    fn push_console_event(
        &mut self,
        event: Event,
        bytes: &mut Vec<u8>,
        pending: &mut VecDeque<Event>,
    ) -> bool {
        bytes.clear();
        collect_reply_bytes(bytes, &event);
        if bytes.is_empty() {
            pending.push_back(event);
        }
        bytes.iter().any(|&byte| self.push(byte))
    }

    fn finish(self) -> io::Result<Vec<u8>> {
        if self.kind == StringReplyKind::Dcs
            && self
                .bytes
                .last()
                .is_some_and(|byte| matches!(byte, 0x18 | 0x1a))
        {
            return Ok(Vec::new());
        }
        if self.truncated {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "terminal reply truncated",
            ));
        }
        Ok(self.bytes)
    }
}

fn incomplete_clipboard_reply() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "clipboard reply did not terminate")
}

enum CursorReportKind {
    Unambiguous,
    Ambiguous,
}

fn plain_cursor_report(bytes: &[u8]) -> Option<(CursorReportKind, usize)> {
    let parameters = bytes
        .strip_prefix(b"\x1b[")
        .or_else(|| bytes.strip_prefix(b"\x9b"))?;
    let end = parameters.iter().position(|&byte| byte == b'R')?;
    let separator = parameters[..end].iter().position(|&byte| byte == b';')?;
    let row = &parameters[..separator];
    let column = &parameters[separator + 1..end];
    if row.is_empty() || column.is_empty() || !row.iter().chain(column).all(u8::is_ascii_digit) {
        return None;
    }
    // CSI 1;<modifier>R can also be F3 with modifiers.
    let kind = if row == b"1" {
        CursorReportKind::Ambiguous
    } else {
        CursorReportKind::Unambiguous
    };
    Some((kind, bytes.len() - parameters.len() + end + 1))
}

impl Reply {
    fn expects_string(
        &self,
        kind: StringReplyKind,
        header: &[u8],
    ) -> bool {
        match (self, kind) {
            (Self::Dcs(prefixes), StringReplyKind::Dcs) => {
                prefixes.iter().any(|prefix| header.ends_with(prefix))
            }
            (Self::Osc52, StringReplyKind::Clipboard) => true,
            _ => false,
        }
    }

    fn for_request(request: &[u8]) -> io::Result<Self> {
        let csi = |prefix: &[u8], suffix| Self::Csi {
            prefix: prefix.to_vec(),
            suffix,
        };
        Ok(match request {
            b"\x1b[c" => Self::Da1,
            b"\x1b[5n" => csi(b"", b"n"),
            b"\x1b[6n" => Self::CursorPosition,
            b"\x1b[?6n" => csi(b"?", b"R"),
            b"\x1b[41+p" => csi(b"41", b"*q"),
            b"\x1bP$q\"p\x1b\\" => Self::Dcs(DECRQSS_REPLIES),
            b"\x1b[1$w" => Self::Dcs(&[b"1$u"]),
            b"\x1b[2$w" => Self::Dcs(&[b"2$u"]),
            b"\x1b[1$u" => Self::Dcs(&[b"1$s"]),
            b"\x1b[2;2$u" => Self::Dcs(&[b"2$s"]),
            b"\x1b]52;c;?\x07" => Self::Osc52,
            request if request.starts_with(b"\x1b[?") && request.ends_with(b"$p") => {
                let mut prefix = request[2..request.len() - 2].to_vec();
                prefix.push(b';');
                Self::Csi {
                    prefix,
                    suffix: b"$y",
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Unknown terminal query",
                ));
            }
        })
    }

    fn range(
        &self,
        bytes: &[u8],
        utf8: Utf8Boundary,
    ) -> Option<Range<usize>> {
        let (introducer, c1) = match self {
            Self::Da1 => return capabilities::da1_reply_range(bytes, utf8),
            Self::CursorPosition | Self::Csi { .. } => (b"\x1b[", 0x9b),
            Self::Dcs(_) => (b"\x1bP", 0x90),
            Self::Osc52 => (b"\x1b]", 0x9d),
        };
        for (start, body) in utf8.control_starts(bytes, *introducer, c1) {
            let end = match self {
                Self::CursorPosition => {
                    plain_cursor_report(&bytes[start..]).map(|(_, len)| start + len)
                }
                _ => self.payload_len(&bytes[body..]).map(|len| body + len),
            };
            if let Some(end) = end {
                return Some(start..end);
            }
        }
        None
    }

    #[cfg(unix)]
    fn could_end_at(
        &self,
        byte: u8,
    ) -> bool {
        match self {
            Self::Da1 => byte == b'c',
            Self::CursorPosition => byte == b'R',
            Self::Csi { suffix, .. } => suffix.last() == Some(&byte),
            Self::Dcs(_) => matches!(byte, b'\\' | 0x9c),
            Self::Osc52 => matches!(byte, b'\\' | 0x9c | 0x07),
        }
    }

    fn payload_len(
        &self,
        payload: &[u8],
    ) -> Option<usize> {
        match self {
            Self::Da1 | Self::CursorPosition => unreachable!(),
            Self::Csi { prefix, suffix } => {
                let rest = payload.strip_prefix(prefix.as_slice())?;
                let params = rest
                    .iter()
                    .take_while(|b| b.is_ascii_digit() || **b == b';')
                    .count();
                if *suffix == b"R" && !rest[..params].contains(&b';') {
                    return None;
                }
                rest[params..]
                    .starts_with(suffix)
                    .then_some(prefix.len() + params + suffix.len())
            }
            Self::Osc52 if !payload.starts_with(b"52;") => None,
            Self::Dcs(prefixes) if !prefixes.iter().any(|prefix| payload.starts_with(prefix)) => {
                None
            }
            Self::Osc52 | Self::Dcs(_) => {
                let mut end = StringEnd::default();
                for (i, &byte) in payload.iter().enumerate() {
                    if matches!(byte, 0x18 | 0x1a) {
                        return None;
                    }
                    if end.push(byte, matches!(self, Self::Osc52)) {
                        return Some(i + 1);
                    }
                }
                None
            }
        }
    }
}

#[test]
fn terminal_replies_leave_unrelated_keys_outside_the_matched_range() {
    let utf8 = Utf8Boundary::default();
    let reply = Reply::for_request(b"\x1b[?1004$p").unwrap();
    let data = b"a\x1b[A\x1b[?2004;1$y\x1b[?1004;2$yq";
    assert_eq!(reply.range(&data[..data.len() - 2], utf8), None);
    assert_eq!(&data[reply.range(data, utf8).unwrap()], b"\x1b[?1004;2$y");

    let reply = Reply::for_request(b"\x1b[1$u").unwrap();
    let data = b"a\x1bP1$s\x1b)B\x1b(B\x1b\\q";
    assert_eq!(reply.range(&data[..data.len() - 2], utf8), None);
    assert_eq!(
        &data[reply.range(data, utf8).unwrap()],
        b"\x1bP1$s\x1b)B\x1b(B\x1b\\"
    );
}

#[test]
fn csi_and_dcs_matchers_distinguish_utf8_from_standalone_c1() {
    let utf8 = Utf8Boundary::default();
    let csi = b"\x9b?1004;2$y";
    let reply = Reply::for_request(b"\x1b[?1004$p").unwrap();
    let bytes = [&b"\xc3\x9b?1004;1$y"[..], csi].concat();
    assert_eq!(&bytes[reply.range(&bytes, utf8).unwrap()], csi);

    let dcs = b"\x901$s\xc3\x9cA\x9c";
    let reply = Reply::for_request(b"\x1b[1$u").unwrap();
    let bytes = [&b"\xc3\x901$s"[..], dcs].concat();
    assert_eq!(&bytes[reply.range(&bytes, utf8).unwrap()], dcs);
}

#[test]
fn cursor_report_matchers_distinguish_plain_and_private_replies() {
    let utf8 = Utf8Boundary::default();
    let plain = Reply::for_request(b"\x1b[6n").unwrap();
    let private = Reply::for_request(b"\x1b[?6n").unwrap();
    let bytes = b"\x1b[1;R\x1b[;2R\x1b[1;2;3R\x1b[?1;2;3R\x1b[1;2R";
    assert_eq!(&bytes[plain.range(bytes, utf8).unwrap()], b"\x1b[1;2R");
    assert_eq!(&bytes[private.range(bytes, utf8).unwrap()], b"\x1b[?1;2;3R");
}

// Cap retained input across the whole probe, including pasted bytes.
// The menu has its own, larger limit for pastes read outside a probe.
#[cfg(unix)]
const MAX_PROBE_BYTES: usize = 64 * 1024;

#[cfg(unix)]
fn read_terminal_reply_from_fd(
    fd: BorrowedFd<'_>,
    reply: &Reply,
    deadline: Instant,
    unread: &mut VecDeque<u8>,
    reply_tail: &mut ReplyTail,
    stream_utf8: &mut Utf8Boundary,
    discarded_paste: &mut Option<PendingPaste>,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut ambiguous_cursor_report = None;
    let mut frame = None::<StringReplyFrame>;
    let mut utf8 = *stream_utf8;
    // A prior probe or a menu read may have buffered the start of a paste.
    let mut paste = PasteFraming::default();
    let mut paste_start = None;
    for (index, &byte) in unread.iter().enumerate() {
        if matches!(reply, Reply::Osc52) && !paste.active && byte == 3 {
            unread.remove(index);
            reply_tail.recover_clipboard(None);
            return Ok(Vec::new());
        }
        if let Some(len) = paste.push(byte) {
            paste_start = paste.active.then_some(index + 1 - len);
        }
    }
    paste.delimiter.utf8 = *stream_utf8;
    let mut paste_idle_until = Instant::now() + PASTE_IDLE_TIMEOUT;
    while Instant::now() < deadline
        && (paste.active
            || discarded_paste.is_some()
            || unread.len() + bytes.len() < MAX_PROBE_BYTES)
    {
        // Leave input after the reply in the TTY, including partial key
        // sequences.
        let mut byte = [0];
        let mut wait_until = reply_tail.wait_until(deadline)?;
        if paste.active {
            wait_until = wait_until.min(paste_idle_until);
        }
        match read_tty(fd, &mut byte, wait_until)? {
            Some(1) => {}
            None if paste.active && wait_until == paste_idle_until => {
                // Drop the unfinished frame before looking for fresh input.
                unread.truncate(paste_start.take().unwrap());
                paste = PasteFraming::default();
                *stream_utf8 = Utf8Boundary::default();
                utf8 = *stream_utf8;
                continue;
            }
            _ => break,
        }
        stream_utf8.continuation(byte[0]);
        let input = reply_tail.discard(&byte)?;
        if discard_paste(discarded_paste, input).is_empty() {
            // The next input byte starts at the live stream boundary, not
            // after any partial key kept in unread while discarding the reply.
            utf8 = *stream_utf8;
            paste.delimiter.utf8 = *stream_utf8;
            continue;
        }
        if frame.is_none() {
            let was_pasting = paste.active;
            let delimiter = paste.push(byte[0]);
            if was_pasting || paste.active {
                paste_idle_until = Instant::now() + PASTE_IDLE_TIMEOUT;
                if !was_pasting {
                    unread.extend(bytes.drain(..));
                    paste_start = Some(unread.len() + 1 - delimiter.unwrap());
                }
                if unread.len() < MAX_PROBE_BYTES {
                    unread.push_back(byte[0]);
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
                utf8 = *stream_utf8;
                continue;
            }
        }
        if matches!(reply, Reply::Osc52) && byte[0] == 3 {
            reply_tail.recover_clipboard(frame);
            unread.extend(bytes);
            return Ok(Vec::new());
        }
        if let Some(current) = &mut frame {
            if current.push(byte[0]) {
                return frame.take().unwrap().finish();
            }
            continue;
        }
        bytes.push(byte[0]);
        if let Some((kind, len)) = string_reply_header(&bytes, utf8) {
            let header = bytes.split_off(bytes.len() - len);
            unread.extend(bytes.drain(..));
            utf8 = *stream_utf8;
            paste = PasteFraming::default();
            frame = reply_tail.begin_frame(reply, kind, header);
            continue;
        }
        if reply.could_end_at(byte[0])
            && let Some(range) = reply.range(&bytes, utf8)
        {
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
                utf8 = *stream_utf8;
                continue;
            }
            unread.extend(&bytes[..range.start]);
            return Ok(bytes[range].to_vec());
        }
    }
    reply_tail.finish_read(reply, deadline, frame)?;
    unread.extend(bytes);
    Ok(ambiguous_cursor_report.map_or_else(Vec::new, |range| unread.drain(range).collect()))
}

#[cfg(all(test, unix))]
#[test]
fn reading_a_complete_reply_leaves_following_keys_in_the_input_stream() {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    let (mut output, mut input) = UnixStream::pair().unwrap();
    let after = b"\x1b[D";
    output.write_all(b"q\x1b[6;11R").unwrap();
    output.write_all(after).unwrap();
    let mut pending = VecDeque::new();
    let reply = read_terminal_reply_from_fd(
        input.as_fd(),
        &Reply::for_request(b"\x1b[6n").unwrap(),
        Instant::now() + Duration::from_secs(1),
        &mut pending,
        &mut ReplyTail::default(),
        &mut Utf8Boundary::default(),
        &mut None,
    )
    .unwrap();
    assert_eq!(reply, b"\x1b[6;11R");
    assert_eq!(pending, [b'q']);
    let mut remaining = [0; 3];
    input
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    input.read_exact(&mut remaining).unwrap();
    assert_eq!(&remaining, after);
}

#[cfg(all(test, unix))]
#[test]
fn raw_probe_accepts_a_row_one_report_when_no_other_report_arrives() {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    let (mut output, input) = UnixStream::pair().unwrap();
    output.write_all(b"a\x1b[1;2Rq").unwrap();
    output.shutdown(Shutdown::Write).unwrap();
    let mut pending = VecDeque::new();
    let reply = read_terminal_reply_from_fd(
        input.as_fd(),
        &Reply::for_request(b"\x1b[6n").unwrap(),
        Instant::now() + Duration::from_secs(1),
        &mut pending,
        &mut ReplyTail::default(),
        &mut Utf8Boundary::default(),
        &mut None,
    )
    .unwrap();
    assert_eq!(reply, b"\x1b[1;2R");
    assert_eq!(pending, *b"aq");
}

#[cfg(all(test, unix))]
#[test]
fn the_raw_probe_preserves_split_utf8_and_accepts_standalone_c1_replies() {
    use std::os::unix::net::UnixStream;

    let (mut output, input) = UnixStream::pair().unwrap();
    let mut unread = VecDeque::from([0xc3]);
    let mut stream_utf8 = Utf8Boundary::default();
    stream_utf8.advance(b"\xc3");
    output
        .write_all(b"\x9d52;\xc3\x901$s\xc3\x9b?63;4;7c")
        .unwrap();
    output.write_all(b"\x901$s\xc3\x9cA\x9c").unwrap();
    output.write_all(b"\x9d52;c;dA==\x9c\x9b?65;4;7c").unwrap();
    let reply = read_terminal_reply_from_fd(
        input.as_fd(),
        &Reply::Da1,
        Instant::now() + Duration::from_secs(1),
        &mut unread,
        &mut ReplyTail::default(),
        &mut stream_utf8,
        &mut None,
    )
    .unwrap();
    assert_eq!(reply, b"\x9b?65;4;7c");
    assert_eq!(unread, *b"\xc3\x9d52;\xc3\x901$s\xc3\x9b?63;4;7c");
}

#[cfg(all(test, unix))]
#[test]
fn a_dcs_reply_can_finish_during_the_next_query_without_leaking_its_tail() {
    use std::os::unix::net::UnixStream;

    let (mut output, input) = UnixStream::pair().unwrap();
    let mut unread = VecDeque::new();
    let mut tail = ReplyTail::default();
    let mut stream_utf8 = Utf8Boundary::default();
    output.write_all(b"x\x1bP1$r63;1\"p\x1b").unwrap();
    let first = read_terminal_reply_from_fd(
        input.as_fd(),
        &Reply::for_request(b"\x1bP$q\"p\x1b\\").unwrap(),
        Instant::now() + Duration::from_millis(100),
        &mut unread,
        &mut tail,
        &mut stream_utf8,
        &mut None,
    )
    .unwrap();
    assert!(first.is_empty());
    assert!(tail.is_pending());
    assert_eq!(unread, [b'x']);

    output.write_all(b"\\q\x1b[?63;4;7c").unwrap();
    let next = read_terminal_reply_from_fd(
        input.as_fd(),
        &Reply::Da1,
        Instant::now() + Duration::from_secs(1),
        &mut unread,
        &mut tail,
        &mut stream_utf8,
        &mut None,
    )
    .unwrap();
    assert_eq!(next, b"\x1b[?63;4;7c");
    assert_eq!(unread, [b'x', b'q']);
}

#[cfg(all(test, unix))]
#[test]
fn clipboard_probe_accepts_a_delayed_reply_and_supports_cancellation() {
    use std::os::unix::net::UnixStream;

    let (mut output, input) = UnixStream::pair().unwrap();
    let clipboard = Reply::for_request(b"\x1b]52;c;?\x07").unwrap();
    let reply = b"\x1b]52;c;dGVzdA==\x07";
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(350));
            output.write_all(reply).unwrap();
        });
        assert_eq!(
            read_terminal_reply_from_fd(
                input.as_fd(),
                &clipboard,
                Instant::now() + demo::CLIPBOARD_REPLY_TIMEOUT,
                &mut VecDeque::new(),
                &mut ReplyTail::default(),
                &mut Utf8Boundary::default(),
                &mut None,
            )
            .unwrap(),
            reply,
        );
    });
    output.write_all(b"\x03").unwrap();
    assert!(
        read_terminal_reply_from_fd(
            input.as_fd(),
            &clipboard,
            Instant::now() + Duration::from_secs(1),
            &mut VecDeque::new(),
            &mut ReplyTail::default(),
            &mut Utf8Boundary::default(),
            &mut None,
        )
        .unwrap()
        .is_empty()
    );
}

#[cfg(all(test, unix))]
#[test]
fn an_oversize_clipboard_reply_is_drained_without_decoding_keys() {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    let (mut output, mut input) = UnixStream::pair().unwrap();
    output
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let clipboard = Reply::for_request(b"\x1b]52;c;?\x07").unwrap();
    let mut pending = VecDeque::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            output.write_all(b"q\x1b]52;c;").unwrap();
            output
                .write_all(&vec![b'A'; CLIPBOARD_REPLY_LIMIT])
                .unwrap();
            output.write_all(b"\x1b\\k").unwrap();
        });
        let error = read_terminal_reply_from_fd(
            input.as_fd(),
            &clipboard,
            Instant::now() + Duration::from_secs(3),
            &mut pending,
            &mut ReplyTail::default(),
            &mut Utf8Boundary::default(),
            &mut None,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(pending, [b'q']);
        input
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut byte = [0];
        input.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"k");
    });
}

#[cfg(any(not(unix), test))]
fn read_terminal_reply_from_events(
    reply: &Reply,
    deadline: Instant,
    pending: &mut VecDeque<Event>,
    reply_tail: &mut ReplyTail,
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
    let mut range = None;
    let mut frame = None::<StringReplyFrame>;
    let mut buffered = reply_tail
        .console_prefix
        .take()
        .map_or_else(Vec::new, |prefix| prefix.events)
        .into_iter();
    while Instant::now() < deadline && input.len() < 4096 {
        let until = reply_tail.wait_until(deadline)?;
        let event = match buffered.next() {
            Some(event) => Some(event),
            None => next_event(until.saturating_duration_since(Instant::now()))?,
        };
        let Some(event) = event else {
            break;
        };
        if discard_reply_event(reply_tail, &event)? {
            continue;
        }
        if matches!(reply, Reply::Osc52) && is_clipboard_cancel(&event) {
            reply_tail.recover_clipboard(frame);
            for (_, event) in input {
                let _ = reply_tail.retain_console_event(event, pending, &[]);
            }
            return Ok(Vec::new());
        }
        if let Some(current) = &mut frame {
            if current.push_console_event(event, &mut bytes, pending) {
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
            frame = reply_tail.begin_frame(reply, kind, header);
            continue;
        }
        range = reply.range(&bytes, Utf8Boundary::default());
        if range.is_some() {
            break;
        }
    }
    reply_tail.finish_read(reply, deadline, frame)?;
    let retained = input.into_iter().filter_map(|(event_bytes, event)| {
        (event_bytes.is_empty()
            || range.as_ref().is_none_or(|reply| {
                event_bytes.end <= reply.start || event_bytes.start >= reply.end
            }))
        .then_some(event)
    });
    for event in retained.chain(buffered) {
        let _ = reply_tail.retain_console_event(event, pending, &[]);
    }
    Ok(range.map_or_else(Vec::new, |range| bytes[range].to_vec()))
}

#[cfg(any(not(unix), test))]
fn is_clipboard_cancel(event: &Event) -> bool {
    matches!(event, Event::Key(key)
        if key.code == KeyCode::Char('c')
            && key.kind != event::KeyEventKind::Release
            && key.modifiers.contains(event::KeyModifiers::CONTROL))
}

#[cfg(any(not(unix), test))]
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
        let mut pending = VecDeque::new();
        let result = read_terminal_reply_from_events(
            &reply,
            Instant::now() + Duration::from_secs(1),
            &mut pending,
            &mut ReplyTail::default(),
            |_| Ok(events.next()),
        )
        .unwrap();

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
    let reply = Reply::for_request(b"\x1b]52;c;?\x07").unwrap();
    let error = read_terminal_reply_from_events(
        &reply,
        Instant::now() + Duration::from_secs(3),
        &mut pending,
        &mut ReplyTail::default(),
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
    let cancel = Event::Key(event::KeyEvent::new(
        KeyCode::Char('c'),
        event::KeyModifiers::CONTROL,
    ));
    let before = Event::Paste("\x03".to_owned());
    let after = Event::Key(KeyCode::Up.into());
    let mut pending = VecDeque::from([before.clone(), cancel, after.clone()]);
    let result = read_terminal_reply_from_events(
        &Reply::Osc52,
        Instant::now() + Duration::from_secs(1),
        &mut pending,
        &mut ReplyTail::default(),
        |_| panic!("queued cancellation must be handled before reading events"),
    )
    .unwrap();
    assert!(result.is_empty());
    assert_eq!(pending, [before, after]);
}

#[test]
fn clipboard_event_cancellation_retains_only_events_outside_the_frame() {
    let cancel = Event::Key(event::KeyEvent::new(
        KeyCode::Char('c'),
        event::KeyModifiers::CONTROL,
    ));
    let mut events = [KeyCode::Char('j'), KeyCode::Esc]
        .into_iter()
        .chain("]52;c;dG".chars().map(KeyCode::Char))
        .map(|key| Event::Key(key.into()))
        .chain([cancel]);
    let mut pending = VecDeque::new();
    let mut tail = ReplyTail::default();
    let reply = read_terminal_reply_from_events(
        &Reply::Osc52,
        Instant::now() + Duration::from_secs(1),
        &mut pending,
        &mut tail,
        |_| Ok(events.next()),
    )
    .unwrap();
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
    let cancel = Event::Key(event::KeyEvent::new(
        KeyCode::Char('c'),
        event::KeyModifiers::CONTROL,
    ));
    let mut replies = [Some(cancel), None].map(|mut event| {
        let mut pending = VecDeque::new();
        let mut tail = ReplyTail::default();
        let reply = read_terminal_reply_from_events(
            &Reply::Osc52,
            Instant::now() + Duration::from_secs(1),
            &mut pending,
            &mut tail,
            |_| Ok(event.take()),
        )
        .unwrap();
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
    let mut tail = ReplyTail {
        console_prefix: Some(ConsoleReplyPrefix {
            events: vec![escape],
            deadline: Instant::now(),
            clipboard: false,
        }),
        ..ReplyTail::default()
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
    let mut events = [
        key(KeyCode::Char('j')),
        key(KeyCode::Esc),
        key(KeyCode::Char(']')),
    ]
    .into_iter();
    let mut pending = VecDeque::new();
    let mut tail = ReplyTail::default();
    let reply = read_terminal_reply_from_events(
        &Reply::Osc52,
        Instant::now() + Duration::from_secs(1),
        &mut pending,
        &mut tail,
        |_| Ok(events.next()),
    )
    .unwrap();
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
    let mut tail = ReplyTail::default();
    tail.recover_clipboard(None);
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
    let mut tail = ReplyTail::default();
    tail.recover_clipboard(None);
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
    let mut tail = ReplyTail {
        pending: Some((
            StringReplyKind::Clipboard,
            StringEnd::default(),
            Instant::now() + window,
        )),
        ..ReplyTail::default()
    };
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
    assert!(tail.discard(b"\x07q").is_err());
}

#[test]
fn console_discards_dcs_replies_that_start_or_finish_after_query_timeout() {
    for header in ["\x1bP1$r", "\u{0090}1$r"] {
        let key = |ch| {
            Event::Key(
                if ch == '\x1b' {
                    KeyCode::Esc
                } else {
                    KeyCode::Char(ch)
                }
                .into(),
            )
        };
        let header: Vec<_> = header.chars().map(key).collect();
        for split in 0..header.len() {
            let mut tail = ReplyTail::default();
            let mut pending = VecDeque::new();
            let mut early = header[..split].iter().cloned();
            let result = read_terminal_reply_from_events(
                &Reply::for_request(b"\x1bP$q\"p\x1b\\").unwrap(),
                Instant::now() + Duration::from_secs(1),
                &mut pending,
                &mut tail,
                |_| Ok(early.next()),
            )
            .unwrap();
            assert!(result.is_empty());
            assert!(pending.is_empty());

            let mut late = header[split..]
                .iter()
                .cloned()
                .chain("63;1\"pq\x1b\\j".chars().map(key));
            assert_eq!(
                next_console_event(
                    &mut tail,
                    &mut pending,
                    Instant::now() + Duration::from_secs(1),
                    |_| Ok(late.next()),
                )
                .unwrap(),
                Some(key('j'))
            );
            assert!(late.next().is_none());
        }
    }
}

#[test]
fn console_displays_requested_dcs_replies_in_the_demo_and_suppresses_them_in_the_menu() {
    for (id, reply, displayed) in [
        (
            demo::LiveId::StateQueries,
            "\x1bP1$r2 q\x1b\\",
            r"\x1bP1$r2 q\x1b\\",
        ),
        (
            demo::LiveId::DecUserKeys,
            "\u{0090}0$r+q\u{009c}",
            r"\x900$r+q\x9c",
        ),
        (
            demo::LiveId::ExtendedReports,
            "\x1bP1+r544E=787465726D\x1b\\",
            r"\x1bP1+r544E=787465726D\x1b\\",
        ),
    ] {
        let key = |ch| {
            Event::Key(
                if ch == '\x1b' {
                    KeyCode::Esc
                } else {
                    KeyCode::Char(ch)
                }
                .into(),
            )
        };
        let mut events = reply
            .chars()
            .chain(['q'])
            .chain(reply.chars())
            .chain(['j'])
            .map(key);
        let mut tail = ReplyTail::default();
        let mut pending = VecDeque::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        let dcs_replies = live_dcs_replies(id);
        let event = console_demo_event(next_console_input(
            &mut tail,
            &mut pending,
            deadline,
            dcs_replies,
            |_| Ok(events.next()),
        ))
        .unwrap();
        assert!(matches!(event, DemoEvent::Display(chunk) if chunk == displayed));
        let event = console_demo_event(next_console_input(
            &mut tail,
            &mut pending,
            deadline,
            dcs_replies,
            |_| Ok(events.next()),
        ))
        .unwrap();
        assert!(matches!(event, DemoEvent::Quit));
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(events.next())).unwrap(),
            Some(key('j'))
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
        let mut tail = ReplyTail::default();
        let mut pending = VecDeque::new();
        let mut events = prefix.iter().cloned();
        assert_eq!(
            next_console_event(&mut tail, &mut pending, deadline, |_| Ok(events.next())).unwrap(),
            None
        );
        tail.console_prefix.as_mut().unwrap().deadline = Instant::now();
        let mut next = mismatch.clone();
        for expected in prefix.iter().cloned().chain(mismatch) {
            assert_eq!(
                next_console_event(&mut tail, &mut pending, deadline, |_| Ok(next.take())).unwrap(),
                Some(expected)
            );
        }
        assert!(tail.console_prefix.is_none());
        assert!(pending.is_empty());
    }
}

#[test]
fn console_dcs_timeout_keeps_the_unfinished_reply_out_of_later_events() {
    let mut events = [KeyCode::Esc]
        .into_iter()
        .chain("P1$r63;1\"p".chars().map(KeyCode::Char))
        .chain([KeyCode::Esc])
        .map(|key| Event::Key(key.into()));
    let mut tail = ReplyTail::default();
    let result = read_terminal_reply_from_events(
        &Reply::for_request(b"\x1bP$q\"p\x1b\\").unwrap(),
        Instant::now() + Duration::from_secs(1),
        &mut VecDeque::new(),
        &mut tail,
        |_| Ok(events.next()),
    )
    .unwrap();
    assert!(result.is_empty());
    assert!(tail.is_pending());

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

fn capture_demo_input<W: Write>(
    out: &mut W,
    input: &mut Input,
    render: impl Fn(&mut W, &[String]) -> io::Result<()>,
    #[cfg(unix)] utf8_mouse: bool,
    #[cfg(not(unix))] dcs_replies: &[&[u8]],
) -> io::Result<()> {
    let mut chunks = Vec::new();
    #[cfg(unix)]
    let mut demo_input = DemoInput {
        utf8_mouse,
        ..DemoInput::default()
    };
    loop {
        #[cfg(unix)]
        let event = capture_demo_preview(input, &mut demo_input)?;
        #[cfg(not(unix))]
        let event = input.poll_demo_event(dcs_replies)?;
        let chunk = match event {
            DemoEvent::Quit => return Ok(()),
            DemoEvent::Ignore => continue,
            DemoEvent::Display(chunk) => chunk,
        };
        if chunks.len() == 12 {
            chunks.remove(0);
        }
        chunks.push(chunk);
        render(out, &chunks)?;
        out.flush()?;
    }
}

enum DemoEvent {
    Quit,
    Ignore,
    Display(String),
}

const PREVIEW_BYTES: usize = 256;

fn format_input_preview(
    bytes: &[u8],
    omitted: usize,
) -> String {
    let escaped = bytes.escape_ascii();
    if omitted == 0 {
        escaped.to_string()
    } else {
        format!("{escaped} [... {omitted} bytes omitted]")
    }
}

#[cfg(unix)]
fn capture_demo_preview(
    input: &mut Input,
    demo_input: &mut DemoInput,
) -> io::Result<DemoEvent> {
    let redraw_at = Instant::now() + Duration::from_millis(250);
    let mut preview = [0; PREVIEW_BYTES];
    let mut shown = 0;
    let mut omitted = 0usize;
    loop {
        let deadline = demo_input
            .paste
            .as_ref()
            .map_or(redraw_at, |paste| redraw_at.min(paste.idle_until));
        let bytes = input.capture_bytes(deadline)?;
        let now = Instant::now();
        if let Some(consumed) = demo_input.quit_key_end(&bytes, now) {
            input.retain_captured_tail(&bytes[consumed..]);
            return Ok(DemoEvent::Quit);
        }
        let count = bytes.len().min(preview.len() - shown);
        preview[shown..shown + count].copy_from_slice(&bytes[..count]);
        shown += count;
        omitted += bytes.len() - count;
        if bytes.len() < unix_input::CAPTURE_BATCH_BYTES || now >= redraw_at {
            break;
        }
    }

    if shown == 0 {
        return Ok(DemoEvent::Ignore);
    }
    Ok(DemoEvent::Display(format_input_preview(
        &preview[..shown],
        omitted,
    )))
}

#[cfg(any(not(unix), test))]
fn live_dcs_replies(id: demo::LiveId) -> &'static [&'static [u8]] {
    match id {
        demo::LiveId::DecUserKeys | demo::LiveId::StateQueries => DECRQSS_REPLIES,
        demo::LiveId::ExtendedReports => &[b"0+r", b"1+r"],
        _ => &[],
    }
}

#[cfg(any(not(unix), test))]
fn console_demo_event(input: io::Result<Option<ConsoleInput>>) -> io::Result<DemoEvent> {
    match input {
        Ok(Some(ConsoleInput::Dcs(bytes))) if !bytes.is_empty() => {
            let shown = bytes.len().min(PREVIEW_BYTES);
            Ok(DemoEvent::Display(format_input_preview(
                &bytes[..shown],
                bytes.len() - shown,
            )))
        }
        Ok(Some(ConsoleInput::Event(event))) => Ok(demo_event(event)),
        Ok(_) => Ok(DemoEvent::Ignore),
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            Ok(DemoEvent::Display("<reply truncated>".to_owned()))
        }
        Err(error) => Err(error),
    }
}

#[cfg(any(not(unix), test))]
fn demo_event(event: Event) -> DemoEvent {
    match event {
        Event::Key(key) if key.kind == event::KeyEventKind::Release => DemoEvent::Ignore,
        Event::Key(key) if matches!(key.code, KeyCode::Char('q' | 'Q')) => DemoEvent::Quit,
        Event::Resize(..) => DemoEvent::Ignore,
        event => DemoEvent::Display(format!("{event:?}")),
    }
}

#[cfg(unix)]
const PASTE_IDLE_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(unix)]
const PASTE_START: &[u8] = b"\x1b[200~";
#[cfg(unix)]
const PASTE_END: &[u8] = b"\x1b[201~";

#[cfg(unix)]
struct PendingPaste {
    end: PasteDelimiter,
    idle_until: Instant,
}

#[cfg(unix)]
#[derive(Default)]
struct PasteDelimiter {
    utf8: Utf8Boundary,
    matched: usize,
    c1: bool,
}

#[cfg(unix)]
impl PasteDelimiter {
    fn push(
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

#[cfg(unix)]
fn discard_paste<'a>(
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

#[cfg(unix)]
#[derive(Default)]
struct PasteFraming {
    delimiter: PasteDelimiter,
    active: bool,
}

#[cfg(unix)]
impl PasteFraming {
    fn push(
        &mut self,
        byte: u8,
    ) -> Option<usize> {
        let delimiter = if self.active { PASTE_END } else { PASTE_START };
        let len = self.delimiter.push(byte, delimiter)?;
        self.active = !self.active;
        Some(len)
    }
}

#[cfg(unix)]
#[derive(Default)]
struct DemoInput {
    parser: vtepp::Parser,
    utf8: Utf8Boundary,
    paste: Option<PendingPaste>,
    prefix: DemoPrefix,
    mouse_bytes: u8,
    utf8_mouse: bool,
}

#[cfg(unix)]
#[derive(Clone, Copy, Default)]
enum DemoPrefix {
    #[default]
    None,
    Escape,
    OscCommand,
    DcsHeader,
    Ss3,
}

#[cfg(unix)]
impl DemoInput {
    fn quit_key_end(
        &mut self,
        bytes: &[u8],
        now: Instant,
    ) -> Option<usize> {
        if bytes.is_empty()
            && self
                .paste
                .as_ref()
                .is_none_or(|paste| now >= paste.idle_until)
        {
            // Give a paste longer than other sequences to resume after a pause.
            *self = Self {
                utf8_mouse: self.utf8_mouse,
                ..Self::default()
            };
        }
        if let Some(paste) = &mut self.paste
            && !bytes.is_empty()
        {
            paste.idle_until = now + PASTE_IDLE_TIMEOUT;
        }
        for (index, &byte) in bytes.iter().enumerate() {
            if let Some(paste) = &mut self.paste {
                if paste.end.push(byte, PASTE_END).is_some() {
                    self.paste = None;
                }
                continue;
            }
            // X10 and legacy mouse fields can contain a literal q. UTF-8
            // tracking uses the same header but sends one scalar per field.
            if self.mouse_bytes > 0 {
                self.mouse_bytes -= 1;
                if self.utf8_mouse && (0xc2..=0xf4).contains(&byte) {
                    self.mouse_bytes = self
                        .mouse_bytes
                        .saturating_add(byte.leading_ones() as u8 - 1);
                }
                continue;
            }
            let continuation = self.utf8.continuation(byte);
            if byte == 0x9b && !continuation {
                self.parser.finish_input();
            }
            // Alt+] and Alt+Shift+P can look like reply introducers.
            // Require the start of a reply header before shielding its text.
            let incomplete_header = match self.prefix {
                DemoPrefix::OscCommand => !matches!(byte, b'0'..=b'9' | b';'),
                DemoPrefix::DcsHeader => !matches!(byte, b' '..=b'?'),
                _ => false,
            };
            if incomplete_header {
                self.parser.parse(b"\x18").for_each(drop);
            }
            // SS3 function and keypad keys use a final byte that can be Q
            // or q. The output parser treats it as ordinary text.
            let ss3_final = matches!(self.prefix, DemoPrefix::Ss3) && (b'@'..=b'~').contains(&byte);
            self.prefix = match (self.prefix, byte) {
                (_, 0x1b) => DemoPrefix::Escape,
                (DemoPrefix::Escape, b']') | (DemoPrefix::OscCommand, b'0'..=b'9') => {
                    DemoPrefix::OscCommand
                }
                (DemoPrefix::Escape, b'P') => DemoPrefix::DcsHeader,
                (DemoPrefix::Escape, b'O') | (DemoPrefix::Ss3, b'0'..=b'9' | b';') => {
                    DemoPrefix::Ss3
                }
                (_, 0x8f) if !continuation => DemoPrefix::Ss3,
                _ => DemoPrefix::None,
            };
            // Stop on the byte that completes the quit key, even when the
            // terminal packed the next menu event into the same read.
            for action in self.parser.parse(&[byte]) {
                match action {
                    vtepp::Action::CsiDispatch {
                        params,
                        intermediates,
                        action: 'M',
                    } if intermediates.as_slice().is_empty() && params.iter().all(|p| p == [0]) => {
                        self.mouse_bytes = 3;
                    }
                    vtepp::Action::CsiDispatch {
                        params,
                        intermediates,
                        action: 'u',
                    } if intermediates.as_slice().is_empty()
                        && matches!(params.iter().next(), Some([113 | 81, ..]))
                        && params
                            .iter()
                            .nth(1)
                            // Num Lock and Caps Lock add 128 and 64 to the modifier field.
                            .is_none_or(|p| {
                                matches!(p, [1 | 65 | 129 | 193] | [1 | 65 | 129 | 193, 1])
                            }) =>
                    {
                        return Some(index + 1);
                    }
                    vtepp::Action::CsiDispatch {
                        params,
                        intermediates,
                        action: '~',
                    } if intermediates.as_slice().is_empty() && params.iter().eq([&[200][..]]) => {
                        self.paste = Some(PendingPaste {
                            end: PasteDelimiter::default(),
                            idle_until: now + PASTE_IDLE_TIMEOUT,
                        });
                    }
                    vtepp::Action::PrintAscii(b"q" | b"Q") if !ss3_final => return Some(index + 1),
                    _ => {}
                }
            }
        }
        None
    }
}

#[cfg(all(test, unix))]
#[test]
fn mouse_coordinates_and_kitty_releases_do_not_quit_capture() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b[M \xe1\xb0q", now), Some(7));
    input.utf8_mouse = true;
    for bytes in [
        b"\x1b[M qQ".as_slice(),
        b"\x1b[M \xc2",
        b"\xa0q",
        b"\x1b[M \xe1\xb0\x80Q",
        b"\x1b[113;1:3u",
    ] {
        assert_eq!(input.quit_key_end(bytes, now), None);
    }
    let press = b"\x1b[113;1;113u";
    assert_eq!(input.quit_key_end(press, now), Some(press.len()));
    let locked = b"\x1b[113:81;193:1;81u";
    assert_eq!(input.quit_key_end(locked, now), Some(locked.len()));
}

#[cfg(all(test, unix))]
#[test]
fn quit_key_between_mouse_events_is_distinct_from_paste_text() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b[20", now), None);
    assert_eq!(input.quit_key_end(b"0~q\x1b[201~", now), None);
    let bytes = b"\x1b[<0;2;3Mq\x1b[B";
    let consumed = input.quit_key_end(bytes, now).unwrap();
    assert_eq!(&bytes[consumed..], b"\x1b[B");
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_accepts_quit_after_alt_right_bracket() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b", now), None);
    assert_eq!(input.quit_key_end(b"]52", now), None);
    assert_eq!(input.quit_key_end(b"q\x1b[B", now), Some(1));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_ignores_quit_inside_an_osc_reply() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b]52", now), None);
    assert_eq!(input.quit_key_end(b";c;q", now), None);
    assert_eq!(input.quit_key_end(b"\x07Q", now), Some(2));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_distinguishes_alt_shift_p_from_a_dcs_reply() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b", now), None);
    assert_eq!(input.quit_key_end(b"P", now), None);
    assert_eq!(input.quit_key_end(b"q\x1b[B", now), Some(1));

    assert_eq!(input.quit_key_end(b"\x1bP", now), None);
    assert_eq!(input.quit_key_end(b"1$rq", now), None);
    assert_eq!(input.quit_key_end(b"\x1b\\Q", now), Some(3));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_ignores_ss3_keys_with_a_quit_letter_as_the_final_byte() {
    let now = Instant::now();
    for prefix in [b"\x1bO".as_slice(), b"\x8f"] {
        for final_bytes in [b"Q".as_slice(), b"q", b"1;2Q"] {
            let mut input = DemoInput::default();
            for &byte in prefix {
                assert_eq!(input.quit_key_end(&[byte], now), None);
            }
            assert_eq!(input.quit_key_end(final_bytes, now), None);
            assert_eq!(input.quit_key_end(b"q\x1b[B", now), Some(1));
        }
    }
    assert_eq!(
        DemoInput::default().quit_key_end(b"\xc3\x8fq", now),
        Some(3)
    );
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_recovers_from_unfinished_sequences_after_idle() {
    let now = Instant::now();
    for prefix in [b"\x1bP1$r".as_slice(), b"\x1b]52;c;", b"\x1b_G", b"\x1bO"] {
        let mut input = DemoInput::default();
        assert_eq!(input.quit_key_end(prefix, now), None);
        assert_eq!(input.quit_key_end(b"", now), None);
        assert_eq!(input.quit_key_end(b"q", now), Some(1));
    }
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_ignores_quit_inside_paste_with_either_csi_form() {
    let now = Instant::now();
    let after_pause = now + PASTE_IDLE_TIMEOUT / 2;
    for start in [b"\x1b[200~".as_slice(), b"\x9b200~", b"\xe0\x9b200~"] {
        for end in [b"\x1b[201~".as_slice(), b"\x9b201~", b"\xf4\x9b201~"] {
            let mut input = DemoInput::default();
            for &byte in start {
                assert_eq!(input.quit_key_end(&[byte], now), None);
            }
            assert_eq!(input.quit_key_end(b"\xc3", now), None);
            assert_eq!(input.quit_key_end(b"", after_pause), None);
            assert_eq!(
                input.quit_key_end(b"\x9b201~q\x1b]unfinished Q", after_pause),
                None
            );
            for &byte in end {
                assert_eq!(input.quit_key_end(&[byte], after_pause), None);
            }
            assert_eq!(input.quit_key_end(b"\x9b<0;2;3Mqr", after_pause), Some(9));
        }
    }
    let mut input = DemoInput::default();
    assert_eq!(input.quit_key_end(b"\xc3\x9b200~q", now), Some(7));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_accepts_quit_after_an_interrupted_paste_goes_idle() {
    let mut input = DemoInput::default();
    let start = Instant::now();
    let resumed = start + PASTE_IDLE_TIMEOUT / 2;
    let expired = resumed + PASTE_IDLE_TIMEOUT;
    assert_eq!(input.quit_key_end(b"\x1b[200~q", start), None);
    assert_eq!(input.quit_key_end(b"", resumed), None);
    assert_eq!(input.quit_key_end(b"Q\x1b[20", resumed), None);
    assert_eq!(input.quit_key_end(b"", start + PASTE_IDLE_TIMEOUT), None);
    assert_eq!(input.quit_key_end(b"", expired), None);
    assert_eq!(input.quit_key_end(b"q\x1b[B", expired), Some(1));
}

fn render_paste_focus_demo(
    out: &mut impl Write,
    chunks: &[String],
) -> io::Result<()> {
    demo::clear_visible_screen(out)?;
    write!(out, "\x1b[1mPaste & Focus\x1b[0m\r\n\r\n")?;
    write!(
        out,
        "Focus reporting and bracketed paste are now enabled.\r\n"
    )?;
    write!(
        out,
        "Paste text, switch focus away and back, then inspect the {} below.\r\n",
        demo::INPUT_CAPTURE_KIND
    )?;
    write!(out, "Press q to return to selftest41.\r\n\r\n")?;
    write!(out, "Recent input chunks:\r\n")?;
    if chunks.is_empty() {
        write!(out, "  <nothing captured yet>\r\n")?;
    } else {
        for chunk in chunks {
            write!(out, "  {chunk}\r\n")?;
        }
    }
    Ok(())
}

fn render_mouse_reporting_demo(
    out: &mut impl Write,
    chunks: &[String],
) -> io::Result<()> {
    demo::clear_visible_screen(out)?;
    write!(out, "\x1b[1mMouse Reporting\x1b[0m\r\n\r\n")?;
    write!(
        out,
        "SGR mouse reporting with any-event tracking is now enabled.\r\n"
    )?;
    write!(
        out,
        "Click, drag, release, and scroll inside the terminal, then inspect the {} below.\r\n",
        demo::INPUT_CAPTURE_KIND
    )?;
    write!(out, "Press q to return to selftest41.\r\n\r\n")?;
    write!(out, "Recent input chunks:\r\n")?;
    if chunks.is_empty() {
        write!(out, "  <nothing captured yet>\r\n")?;
    } else {
        for chunk in chunks {
            write!(out, "  {chunk}\r\n")?;
        }
    }
    Ok(())
}

#[cfg(any(not(unix), test))]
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

use std::collections::VecDeque;
use std::io;
use std::io::Stdout;
use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsFd;
use std::time::Duration;
use std::time::Instant;

use crossterm::cursor;
use crossterm::event;
use crossterm::event::DisableMouseCapture;
use crossterm::event::EnableMouseCapture;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::execute;
use crossterm::terminal;
use crossterm::terminal::EnterAlternateScreen;
use crossterm::terminal::LeaveAlternateScreen;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
#[cfg(unix)]
use rustix::event::PollFd;
#[cfg(unix)]
use rustix::event::PollFlags;
#[cfg(unix)]
use rustix::event::Timespec;

use crate::capabilities;
use crate::capabilities::CapabilityReport;
use crate::demo;
use crate::demo::DemoId;

pub struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    _restore: RestoreTerminal,
    pending_input: VecDeque<Event>,
}

struct RestoreTerminal;

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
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
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self {
            terminal,
            _restore: restore,
            pending_input: VecDeque::new(),
        })
    }

    pub fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<Stdout>> {
        &mut self.terminal
    }

    pub fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<Option<Event>> {
        if let Some(event) = self.pending_input.pop_front() {
            return Ok(Some(event));
        }
        if event::poll(timeout)? {
            return Ok(Some(event::read()?));
        }
        Ok(None)
    }

    pub fn probe_capabilities(&mut self) -> io::Result<CapabilityReport> {
        let out = self.terminal.backend_mut();
        write!(out, "\x1b[c")?;
        out.flush()?;
        let deadline = Instant::now() + Duration::from_millis(250);
        #[cfg(unix)]
        let reply = read_da1_from_stdin(deadline, &mut self.pending_input)?;
        #[cfg(not(unix))]
        let reply = read_da1_from_events(deadline, &mut self.pending_input)?;
        Ok(reply.unwrap_or_else(capabilities::fallback_report))
    }

    pub fn run_demo(
        &mut self,
        demo_id: DemoId,
        capabilities: &CapabilityReport,
        disposable: bool,
    ) -> io::Result<()> {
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
        );
        // These demos can alter settings that survive an alternate screen
        // or cover portions of the primary screen.
        let uses_disposable = uses_primary
            || matches!(
                demo_id,
                DemoId::Tabs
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
            } else {
                let mut read_reply = |timeout: Duration| read_reply_bytes(timeout);
                demo::run_demo(
                    out,
                    demo_id,
                    capabilities,
                    terminal::size()?.0,
                    &mut read_reply,
                )?;
            }
        }
        wait_for_keypress()?;
        let reset = uses_disposable && disposable;
        if reset {
            let out = self.terminal.backend_mut();
            write!(out, "\x1bc")?;
            out.flush()?;
        }
        self.resume_tui(reset)
    }

    fn run_paste_focus_demo(&mut self) -> io::Result<()> {
        self.suspend_tui(false)?;
        {
            let out = self.terminal.backend_mut();
            render_paste_focus_demo(out, &[])?;
            write!(out, "\x1b[?1004;2004s\x1b[?1004h\x1b[?2004h")?;
            out.flush()?;
        }

        capture_demo_input(self.terminal.backend_mut(), render_paste_focus_demo)?;

        {
            let out = self.terminal.backend_mut();
            write!(out, "\x1b[?2004l\x1b[?1004l\x1b[?1004;2004r")?;
            out.flush()?;
        }
        self.resume_tui(false)
    }

    fn run_mouse_reporting_demo(&mut self) -> io::Result<()> {
        self.suspend_tui(false)?;
        {
            let out = self.terminal.backend_mut();
            render_mouse_reporting_demo(out, &[])?;
            #[cfg(not(unix))]
            execute!(out, EnableMouseCapture)?;
            write!(out, "\x1b[?1003h\x1b[?1006h")?;
            out.flush()?;
        }

        capture_demo_input(self.terminal.backend_mut(), render_mouse_reporting_demo)?;

        {
            let out = self.terminal.backend_mut();
            #[cfg(not(unix))]
            execute!(out, DisableMouseCapture)?;
            write!(out, "\x1b[?1006l\x1b[?1003l")?;
            out.flush()?;
        }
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
        self.terminal.autoresize()?;
        self.terminal.clear()?;
        Ok(())
    }
}

#[cfg(unix)]
fn read_da1_from_stdin(
    deadline: Instant,
    pending: &mut VecDeque<Event>,
) -> io::Result<Option<CapabilityReport>> {
    let stdin = io::stdin().lock();
    let fd = stdin.as_fd();
    let mut bytes = Vec::new();
    let mut report = None;
    while Instant::now() < deadline && bytes.len() < 4096 {
        let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(remaining).map_err(io::Error::other)?;
        if rustix::event::poll(&mut fds, Some(&timeout)).map_err(io::Error::other)? == 0 {
            break;
        }
        // Leave input following the reply in the TTY's queue for crossterm.
        let mut byte = [0];
        if rustix::io::read(fd, &mut byte).map_err(io::Error::other)? == 0 {
            break;
        }
        bytes.push(byte[0]);
        if byte[0] == b'c'
            && let Some(range) = capabilities::da1_reply_range(&bytes)
        {
            report = capabilities::parse_da1_reply(&bytes[range.clone()]);
            bytes.truncate(range.start);
            break;
        }
    }
    retain_probe_keys(&bytes, pending);
    Ok(report)
}

#[cfg(unix)]
fn retain_probe_keys(
    mut bytes: &[u8],
    pending: &mut VecDeque<Event>,
) {
    const NAVIGATION: &[(&[u8], KeyCode)] = &[
        (b"\x1b[A", KeyCode::Up),
        (b"\x1bOA", KeyCode::Up),
        (b"\x1b[B", KeyCode::Down),
        (b"\x1bOB", KeyCode::Down),
        (b"\x1b[H", KeyCode::Home),
        (b"\x1bOH", KeyCode::Home),
        (b"\x1b[F", KeyCode::End),
        (b"\x1bOF", KeyCode::End),
        (b"\x1b[1~", KeyCode::Home),
        (b"\x1b[4~", KeyCode::End),
    ];
    while let Some((&byte, remaining)) = bytes.split_first() {
        let key = if let Some((sequence, key)) = NAVIGATION
            .iter()
            .find(|(sequence, _)| bytes.starts_with(sequence))
        {
            bytes = &bytes[sequence.len()..];
            Some(*key)
        } else {
            bytes = remaining;
            match byte {
                0x1b => Some(KeyCode::Esc),
                b'\r' | b'\n' => Some(KeyCode::Enter),
                b' '..=b'~' => Some(KeyCode::Char(char::from(byte))),
                _ => None,
            }
        };
        if let Some(key) = key {
            pending.push_back(Event::Key(key.into()));
        }
    }
}

#[cfg(not(unix))]
fn read_da1_from_events(
    deadline: Instant,
    pending: &mut VecDeque<Event>,
) -> io::Result<Option<CapabilityReport>> {
    let mut bytes = Vec::new();
    let mut input = Vec::new();
    let mut reply = None;
    while Instant::now() < deadline && input.len() < 4096 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !event::poll(remaining)? {
            break;
        }
        let event = event::read()?;
        let start = bytes.len();
        collect_reply_bytes(&mut bytes, &event);
        input.push((start..bytes.len(), event));
        if let Some(range) = capabilities::da1_reply_range(&bytes) {
            reply = Some(range);
            break;
        }
    }
    for (range, event) in input {
        if range.is_empty()
            || reply
                .as_ref()
                .is_none_or(|reply| range.end <= reply.start || range.start >= reply.end)
        {
            pending.push_back(event);
        }
    }
    Ok(reply.and_then(|range| capabilities::parse_da1_reply(&bytes[range])))
}

pub fn read_reply_bytes(timeout: Duration) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        return read_reply_bytes_from_stdin(Instant::now() + timeout);
    }

    #[allow(unreachable_code)]
    read_reply_bytes_from_events(Instant::now() + timeout)
}

#[cfg(unix)]
fn read_reply_bytes_from_stdin(deadline: Instant) -> io::Result<Vec<u8>> {
    let stdin = io::stdin();
    let stdin = stdin.lock();
    let fd = stdin.as_fd();
    let mut bytes = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = remaining.min(Duration::from_millis(25));
        let mut poll_fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
        let timeout = Timespec::try_from(timeout).map_err(io::Error::other)?;
        let ready = rustix::event::poll(&mut poll_fds, Some(&timeout)).map_err(io::Error::other)?;
        if ready == 0 {
            continue;
        }

        let mut buf = [0u8; 256];
        let read = rustix::io::read(fd, &mut buf).map_err(io::Error::other)?;
        if read == 0 {
            continue;
        }
        bytes.extend_from_slice(&buf[..read]);
    }
    Ok(bytes)
}

fn read_reply_bytes_from_events(deadline: Instant) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !event::poll(remaining.min(Duration::from_millis(25)))? {
            continue;
        }
        let event = event::read()?;
        collect_reply_bytes(&mut bytes, &event);
    }
    Ok(bytes)
}

fn capture_demo_input<W: Write>(
    out: &mut W,
    render: fn(&mut W, &[String]) -> io::Result<()>,
) -> io::Result<()> {
    let mut chunks = Vec::new();
    loop {
        #[cfg(unix)]
        let chunk = {
            let bytes = read_reply_bytes(Duration::from_millis(250))?;
            if bytes == b"q" || bytes == b"Q" {
                return Ok(());
            }
            if bytes.is_empty() {
                continue;
            }
            demo::format_bytes(&bytes)
        };
        #[cfg(not(unix))]
        let chunk = match event::read()? {
            Event::Key(key) if matches!(key.code, KeyCode::Char('q' | 'Q')) => return Ok(()),
            Event::Resize(..) => continue,
            event => format!("{event:?}"),
        };
        if chunks.len() == 12 {
            chunks.remove(0);
        }
        chunks.push(chunk);
        render(out, &chunks)?;
        out.flush()?;
    }
}

fn wait_for_keypress() -> io::Result<()> {
    loop {
        match event::read()? {
            Event::Key(_) | Event::Mouse(_) => return Ok(()),
            _ => {}
        }
    }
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

fn collect_reply_bytes(
    bytes: &mut Vec<u8>,
    event: &Event,
) {
    let Event::Key(key) = event else {
        return;
    };
    match key.code {
        KeyCode::Esc => bytes.push(0x1b),
        KeyCode::Enter => bytes.push(b'\r'),
        KeyCode::Tab => bytes.push(b'\t'),
        KeyCode::Backspace => bytes.push(0x7f),
        KeyCode::Char(ch) => {
            let mut buf = [0; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        _ => {}
    }
}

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
            write!(out, "\x1b[?1003h\x1b[?1006h\x1b[?2004h")?;
            out.flush()?;
        }

        capture_demo_input(self.terminal.backend_mut(), render_mouse_reporting_demo)?;

        {
            let out = self.terminal.backend_mut();
            #[cfg(not(unix))]
            execute!(out, DisableMouseCapture)?;
            write!(out, "\x1b[?2004l\x1b[?1006l\x1b[?1003l")?;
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
    bytes: &[u8],
    pending: &mut VecDeque<Event>,
) {
    use crossterm::event::KeyModifiers;

    let text = String::from_utf8_lossy(bytes);
    let mut input = text.as_ref();
    while let Some(mut ch) = input.chars().next() {
        input = &input[ch.len_utf8()..];
        let mut mods = KeyModifiers::empty();
        if ch == '\x1b' {
            if let Some(sequence) = input.strip_prefix(['[', 'O']) {
                let Some(end) = sequence.find(|ch: char| ('@'..='~').contains(&ch)) else {
                    break;
                };
                let (params, after_params) = sequence.split_at(end);
                let final_byte = after_params.as_bytes()[0];
                input = &after_params[1..];
                pending.extend(probe_sequence_event(params, final_byte));
                continue;
            }
            if let Some(next) = input.chars().next().filter(|next| *next != '\x1b') {
                ch = next;
                input = &input[next.len_utf8()..];
                mods |= KeyModifiers::ALT;
            }
        }
        let key = match ch {
            '\x1b' => KeyCode::Esc,
            '\r' | '\n' => KeyCode::Enter,
            '\t' => KeyCode::Tab,
            '\x7f' => KeyCode::Backspace,
            '\x01'..='\x1a' => {
                mods |= KeyModifiers::CONTROL;
                KeyCode::Char(char::from(b'a' + ch as u8 - 1))
            }
            _ => KeyCode::Char(ch),
        };
        pending.push_back(Event::Key(event::KeyEvent::new(key, mods)));
    }
}

#[cfg(unix)]
fn probe_sequence_event(
    params: &str,
    final_byte: u8,
) -> Option<Event> {
    use crossterm::event::KeyModifiers;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    if let Some(params) = params.strip_prefix('<') {
        let mut values = params.split(';').map(|field| field.parse::<u16>().ok());
        let button = values.next()??;
        let column = values.next()??.checked_sub(1)?;
        let row = values.next()??.checked_sub(1)?;
        let kind = match (button & !28, final_byte) {
            (0, b'M') => MouseEventKind::Down(MouseButton::Left),
            (64, b'M') => MouseEventKind::ScrollUp,
            (65, b'M') => MouseEventKind::ScrollDown,
            _ => return None,
        };
        return Some(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: probe_modifiers((button >> 2) as u8),
        }));
    }

    let mut fields = params.split(';');
    let first = fields.next()?;
    let key = match (final_byte, first) {
        (b'A', _) => KeyCode::Up,
        (b'B', _) => KeyCode::Down,
        (b'H', _) | (b'~', "1" | "7") => KeyCode::Home,
        (b'F', _) | (b'~', "4" | "8") => KeyCode::End,
        (b'M', "") => KeyCode::Enter,
        (b'u', codepoint) => KeyCode::Char(char::from_u32(codepoint.parse().ok()?)?),
        _ => return None,
    };
    let modifiers = fields
        .next()
        .and_then(|field| field.parse::<u8>().ok())
        .map_or(KeyModifiers::empty(), |bits| {
            probe_modifiers(bits.saturating_sub(1))
        });
    Some(Event::Key(event::KeyEvent::new(key, modifiers)))
}

#[cfg(unix)]
fn probe_modifiers(bits: u8) -> event::KeyModifiers {
    [
        (1, event::KeyModifiers::SHIFT),
        (2, event::KeyModifiers::ALT),
        (4, event::KeyModifiers::CONTROL),
    ]
    .into_iter()
    .filter_map(|(bit, modifier)| (bits & bit != 0).then_some(modifier))
    .fold(event::KeyModifiers::empty(), |mods, modifier| {
        mods | modifier
    })
}

#[cfg(all(test, unix))]
#[test]
fn probe_keeps_menu_navigation_and_mouse_input_before_the_reply() {
    use crossterm::event::KeyModifiers;
    use crossterm::event::MouseEventKind;

    let mut events = VecDeque::new();
    retain_probe_keys("\u{00e9}\x1b[1;5A\x1b[<64;3;2M".as_bytes(), &mut events);
    assert_eq!(
        events.pop_front(),
        Some(Event::Key(KeyCode::Char('\u{00e9}').into()))
    );
    assert_eq!(
        events.pop_front(),
        Some(Event::Key(event::KeyEvent::new(
            KeyCode::Up,
            KeyModifiers::CONTROL
        )))
    );
    assert!(
        matches!(events.pop_front(), Some(Event::Mouse(mouse)) if mouse.kind == MouseEventKind::ScrollUp && mouse.column == 2 && mouse.row == 1)
    );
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
    #[cfg(unix)]
    let mut input = DemoInput::default();
    loop {
        #[cfg(unix)]
        let chunk = {
            let bytes = read_reply_bytes(Duration::from_millis(250))?;
            if input.has_quit_key(&bytes) {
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

#[cfg(unix)]
#[derive(Default)]
struct DemoInput {
    parser: vtepp::Parser,
    pasting: bool,
}

#[cfg(unix)]
impl DemoInput {
    fn has_quit_key(
        &mut self,
        bytes: &[u8],
    ) -> bool {
        for action in self.parser.parse(bytes) {
            match action {
                vtepp::Action::CsiDispatch {
                    params,
                    action: '~',
                    ..
                } => match params.iter().next() {
                    Some([200]) => self.pasting = true,
                    Some([201]) => self.pasting = false,
                    _ => {}
                },
                vtepp::Action::PrintAscii(text)
                    if !self.pasting && text.iter().any(|byte| matches!(byte, b'q' | b'Q')) =>
                {
                    return true;
                }
                vtepp::Action::PrintText(text) if !self.pasting && text.contains(['q', 'Q']) => {
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

#[cfg(all(test, unix))]
#[test]
fn quit_key_between_mouse_events_is_distinct_from_paste_text() {
    let mut input = DemoInput::default();
    assert!(!input.has_quit_key(b"\x1b[20"));
    assert!(!input.has_quit_key(b"0~q\x1b[201~"));
    assert!(input.has_quit_key(b"\x1b[<0;2;3Mq"));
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

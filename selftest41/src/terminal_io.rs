use std::collections::VecDeque;
use std::io;
use std::io::Stdout;
use std::io::Write;
use std::ops::Range;
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::fd::BorrowedFd;
use std::time::Duration;
use std::time::Instant;

use crossterm::cursor;
use crossterm::event;
use crossterm::event::DisableMouseCapture;
use crossterm::event::EnableMouseCapture;
use crossterm::event::Event;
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
        let reply = read_terminal_reply(&Reply::Da1, deadline, &mut self.pending_input)?;
        Ok(capabilities::parse_da1_reply(&reply).unwrap_or_else(capabilities::fallback_report))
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
                let pending = &mut self.pending_input;
                let mut read_reply = |request: &[u8], timeout| {
                    read_terminal_reply(
                        &Reply::for_request(request)?,
                        Instant::now() + timeout,
                        pending,
                    )
                };
                demo::run_demo(
                    out,
                    demo_id,
                    capabilities,
                    terminal::size()?.0,
                    &mut read_reply,
                )?;
            }
        }
        loop {
            match self.poll_event(Duration::from_secs(1))? {
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press => break,
                Some(Event::Mouse(mouse)) if matches!(mouse.kind, MouseEventKind::Down(_)) => break,
                _ => {}
            }
        }
        let reset = uses_disposable && disposable;
        if reset {
            let out = self.terminal.backend_mut();
            write!(out, "\x1bc")?;
            out.flush()?;
        }
        self.resume_tui(reset)
    }

    fn run_paste_focus_demo(&mut self) -> io::Result<()> {
        self.transfer_demo_typeahead()?;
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
            &mut self.pending_input,
            render_paste_focus_demo,
        )?;

        restore.restore()?;
        self.resume_tui(false)
    }

    fn run_mouse_reporting_demo(&mut self) -> io::Result<()> {
        self.transfer_demo_typeahead()?;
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
            &mut self.pending_input,
            render_mouse_reporting_demo,
        )?;

        restore.restore()?;
        self.resume_tui(false)
    }

    fn transfer_demo_typeahead(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        while event::poll(Duration::ZERO)? {
            // Crossterm can already own events from the same read as Enter.
            // Pass those events to the demo before it reads stdin directly.
            self.pending_input.push_back(event::read()?);
        }
        Ok(())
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
        // Fullscreen resize also clears the viewport and resets the diff
        // buffer, without asking the terminal for its cursor position.
        let size = self.terminal.size()?;
        self.terminal.resize(size.into())
    }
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
        (b'C', _) => KeyCode::Right,
        (b'D', _) => KeyCode::Left,
        (b'H', _) | (b'~', "1" | "7") => KeyCode::Home,
        (b'F', _) | (b'~', "4" | "8") => KeyCode::End,
        (b'~', "5") => KeyCode::PageUp,
        (b'~', "6") => KeyCode::PageDown,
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

#[cfg(unix)]
fn capture_input_bytes(deadline: Instant) -> io::Result<Option<Vec<u8>>> {
    let stdin = io::stdin();
    let stdin = stdin.lock();
    let fd = stdin.as_fd();
    let mut bytes = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = remaining.min(Duration::from_millis(25));
        let mut poll_fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
        let timeout = Timespec::try_from(timeout).map_err(io::Error::other)?;
        let ready = match rustix::event::poll(&mut poll_fds, Some(&timeout)) {
            Err(rustix::io::Errno::INTR) => continue,
            result => result.map_err(io::Error::other)?,
        };
        if ready == 0 {
            continue;
        }

        let mut buf = [0u8; 256];
        let read = match rustix::io::read(fd, &mut buf) {
            Err(rustix::io::Errno::INTR) => continue,
            result => result.map_err(io::Error::other)?,
        };
        if read == 0 {
            return Ok(None);
        }
        bytes.extend_from_slice(&buf[..read]);
    }
    Ok(Some(bytes))
}

enum Reply {
    Da1,
    Csi {
        prefix: Vec<u8>,
        suffix: &'static [u8],
    },
    Dcs(&'static [&'static [u8]]),
    Osc52,
}

const CLIPBOARD_REPLY_LIMIT: usize = 64 * 1024;

fn clipboard_reply_header_len(bytes: &[u8]) -> Option<usize> {
    [b"\x1b]52;".as_slice(), b"\x9d52;"]
        .into_iter()
        .find(|header| bytes.ends_with(header))
        .map(<[u8]>::len)
}

struct ClipboardReplyFrame {
    bytes: Vec<u8>,
    escaped: bool,
    truncated: bool,
}

impl ClipboardReplyFrame {
    fn new(header: Vec<u8>) -> Self {
        Self {
            bytes: header,
            escaped: false,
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
        let finished = matches!(byte, 0x07 | 0x9c) || (self.escaped && byte == b'\\');
        self.escaped = byte == 0x1b;
        finished
    }

    fn finish(self) -> io::Result<Vec<u8>> {
        if self.truncated {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "clipboard reply truncated",
            ));
        }
        Ok(self.bytes)
    }
}

fn incomplete_clipboard_reply() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "clipboard reply did not terminate")
}

impl Reply {
    fn for_request(request: &[u8]) -> io::Result<Self> {
        let csi = |prefix: &[u8], suffix| Self::Csi {
            prefix: prefix.to_vec(),
            suffix,
        };
        Ok(match request {
            b"\x1b[c" => Self::Da1,
            b"\x1b[5n" => csi(b"", b"n"),
            b"\x1b[6n" => csi(b"", b"R"),
            b"\x1b[?6n" => csi(b"?", b"R"),
            b"\x1b[41+p" => csi(b"41", b"*q"),
            b"\x1bP$q\"p\x1b\\" => Self::Dcs(&[b"0$r", b"1$r"]),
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
    ) -> Option<Range<usize>> {
        let (introducer, c1) = match self {
            Self::Da1 => return capabilities::da1_reply_range(bytes),
            Self::Csi { .. } => (b"\x1b[", 0x9b),
            Self::Dcs(_) => (b"\x1bP", 0x90),
            Self::Osc52 => (b"\x1b]", 0x9d),
        };
        for (start, &byte) in bytes.iter().enumerate() {
            let header = if byte == c1 {
                1
            } else if bytes[start..].starts_with(introducer) {
                2
            } else {
                continue;
            };
            let payload = &bytes[start + header..];
            if let Some(len) = self.payload_len(payload) {
                return Some(start..start + header + len);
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
            Self::Da1 => unreachable!(),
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
                for (i, &byte) in payload.iter().enumerate() {
                    match byte {
                        0x9c => return Some(i + 1),
                        0x07 if matches!(self, Self::Osc52) => return Some(i + 1),
                        0x1b if payload.get(i + 1) == Some(&b'\\') => return Some(i + 2),
                        0x18 | 0x1a => return None,
                        _ => {}
                    }
                }
                None
            }
        }
    }
}

#[test]
fn terminal_replies_leave_unrelated_keys_outside_the_matched_range() {
    let reply = Reply::for_request(b"\x1b[?1004$p").unwrap();
    let data = b"a\x1b[A\x1b[?2004;1$y\x1b[?1004;2$yq";
    assert_eq!(reply.range(&data[..data.len() - 2]), None);
    assert_eq!(&data[reply.range(data).unwrap()], b"\x1b[?1004;2$y");

    let reply = Reply::for_request(b"\x1b[1$u").unwrap();
    let data = b"a\x1bP1$s\x1b)B\x1b(B\x1b\\q";
    assert_eq!(reply.range(&data[..data.len() - 2]), None);
    assert_eq!(
        &data[reply.range(data).unwrap()],
        b"\x1bP1$s\x1b)B\x1b(B\x1b\\"
    );
}

#[cfg(unix)]
fn read_terminal_reply(
    reply: &Reply,
    deadline: Instant,
    pending: &mut VecDeque<Event>,
) -> io::Result<Vec<u8>> {
    let stdin = io::stdin().lock();
    read_terminal_reply_from_fd(stdin.as_fd(), reply, deadline, pending)
}

#[cfg(unix)]
fn read_terminal_reply_from_fd(
    fd: BorrowedFd<'_>,
    reply: &Reply,
    deadline: Instant,
    pending: &mut VecDeque<Event>,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut clipboard = None::<ClipboardReplyFrame>;
    while Instant::now() < deadline && bytes.len() < 64 * 1024 {
        let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(remaining).map_err(io::Error::other)?;
        let ready = match rustix::event::poll(&mut fds, Some(&timeout)) {
            Err(rustix::io::Errno::INTR) => continue,
            result => result.map_err(io::Error::other)?,
        };
        if ready == 0 {
            break;
        }
        // Leave input after the reply in the TTY, including partial key
        // sequences.
        let mut byte = [0];
        let read = match rustix::io::read(fd, &mut byte) {
            Err(rustix::io::Errno::INTR) => continue,
            result => result.map_err(io::Error::other)?,
        };
        if read == 0 {
            break;
        }
        if let Some(frame) = &mut clipboard {
            if frame.push(byte[0]) {
                return clipboard.take().unwrap().finish();
            }
            continue;
        }
        if matches!(reply, Reply::Osc52) && byte[0] == 3 {
            retain_probe_keys(&bytes, pending);
            return Ok(Vec::new());
        }
        bytes.push(byte[0]);
        if matches!(reply, Reply::Osc52)
            && let Some(len) = clipboard_reply_header_len(&bytes)
        {
            let header = bytes.split_off(bytes.len() - len);
            retain_probe_keys(&bytes, pending);
            bytes.clear();
            clipboard = Some(ClipboardReplyFrame::new(header));
            continue;
        }
        if reply.could_end_at(byte[0])
            && let Some(range) = reply.range(&bytes)
        {
            retain_probe_keys(&bytes[..range.start], pending);
            return Ok(bytes[range].to_vec());
        }
    }
    if clipboard.is_some() {
        return Err(incomplete_clipboard_reply());
    }
    retain_probe_keys(&bytes, pending);
    Ok(Vec::new())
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
    )
    .unwrap();
    assert_eq!(reply, b"\x1b[6;11R");
    assert_eq!(pending, [Event::Key(KeyCode::Char('q').into())]);
    let mut remaining = [0; 3];
    input
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    input.read_exact(&mut remaining).unwrap();
    assert_eq!(&remaining, after);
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
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(pending, [Event::Key(KeyCode::Char('q').into())]);
        input
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut byte = [0];
        input.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"k");
    });
}

#[cfg(not(unix))]
fn read_terminal_reply(
    reply: &Reply,
    deadline: Instant,
    pending: &mut VecDeque<Event>,
) -> io::Result<Vec<u8>> {
    read_terminal_reply_from_events(reply, deadline, pending, |remaining| {
        if event::poll(remaining)? {
            event::read().map(Some)
        } else {
            Ok(None)
        }
    })
}

#[cfg(any(not(unix), test))]
fn read_terminal_reply_from_events(
    reply: &Reply,
    deadline: Instant,
    pending: &mut VecDeque<Event>,
    mut next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut input = Vec::new();
    let mut range = None;
    let mut clipboard = None::<ClipboardReplyFrame>;
    while Instant::now() < deadline && input.len() < 4096 {
        let Some(event) = next_event(deadline.saturating_duration_since(Instant::now()))? else {
            break;
        };
        if let Some(frame) = &mut clipboard {
            bytes.clear();
            collect_reply_bytes(&mut bytes, &event);
            for &byte in &bytes {
                if frame.push(byte) {
                    return clipboard.take().unwrap().finish();
                }
            }
            continue;
        }
        if matches!(reply, Reply::Osc52)
            && matches!(&event, Event::Key(key)
                if key.code == KeyCode::Char('c')
                    && key.kind != event::KeyEventKind::Release
                    && key.modifiers.contains(event::KeyModifiers::CONTROL))
        {
            break;
        }
        let start = bytes.len();
        collect_reply_bytes(&mut bytes, &event);
        input.push((start..bytes.len(), event));
        if matches!(reply, Reply::Osc52)
            && let Some(len) = clipboard_reply_header_len(&bytes)
        {
            let header_start = bytes.len() - len;
            pending.extend(input.drain(..).filter_map(|(span, event)| {
                (span.is_empty() || span.end <= header_start).then_some(event)
            }));
            clipboard = Some(ClipboardReplyFrame::new(bytes.split_off(header_start)));
            continue;
        }
        range = reply.range(&bytes);
        if range.is_some() {
            break;
        }
    }
    if clipboard.is_some() {
        return Err(incomplete_clipboard_reply());
    }
    pending.extend(input.into_iter().filter_map(|(event_bytes, event)| {
        (event_bytes.is_empty()
            || range.as_ref().is_none_or(|reply| {
                event_bytes.end <= reply.start || event_bytes.start >= reply.end
            }))
        .then_some(event)
    }));
    Ok(range.map_or_else(Vec::new, |range| bytes[range].to_vec()))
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
        |_| Ok(events.next()),
    )
    .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    assert!(pending.is_empty());
    assert_eq!(events.next(), Some(Event::Key(KeyCode::Char('k').into())));
    assert!(events.next().is_none());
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
    pending: &mut VecDeque<Event>,
    render: fn(&mut W, &[String]) -> io::Result<()>,
) -> io::Result<()> {
    let mut chunks = Vec::new();
    #[cfg(unix)]
    let mut input = DemoInput::default();
    loop {
        let chunk = if let Some(event) = pending.pop_front() {
            match demo_event(event) {
                DemoEvent::Quit => return Ok(()),
                DemoEvent::Ignore => continue,
                DemoEvent::Display(chunk) => chunk,
            }
        } else {
            #[cfg(unix)]
            {
                let Some(bytes) = capture_input_bytes(Instant::now() + Duration::from_millis(250))?
                else {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "terminal input closed",
                    ));
                };
                if let Some(consumed) = input.quit_key_end(&bytes) {
                    retain_probe_keys(&bytes[consumed..], pending);
                    return Ok(());
                }
                if bytes.is_empty() {
                    continue;
                }
                demo::format_bytes(&bytes)
            }
            #[cfg(not(unix))]
            match demo_event(event::read()?) {
                DemoEvent::Quit => return Ok(()),
                DemoEvent::Ignore => continue,
                DemoEvent::Display(chunk) => chunk,
            }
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

fn demo_event(event: Event) -> DemoEvent {
    match event {
        Event::Key(key) if key.kind == event::KeyEventKind::Release => DemoEvent::Ignore,
        Event::Key(key) if matches!(key.code, KeyCode::Char('q' | 'Q')) => DemoEvent::Quit,
        Event::Resize(..) => DemoEvent::Ignore,
        event => DemoEvent::Display(format!("{event:?}")),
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
    fn quit_key_end(
        &mut self,
        bytes: &[u8],
    ) -> Option<usize> {
        for (index, byte) in bytes.iter().enumerate() {
            // Stop on the byte that completes the quit key, even when the
            // terminal packed the next menu event into the same read.
            for action in self.parser.parse(std::slice::from_ref(byte)) {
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
                    vtepp::Action::PrintAscii(b"q" | b"Q") if !self.pasting => {
                        return Some(index + 1);
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

#[cfg(all(test, unix))]
#[test]
fn quit_key_between_mouse_events_is_distinct_from_paste_text() {
    let mut input = DemoInput::default();
    assert_eq!(input.quit_key_end(b"\x1b[20"), None);
    assert_eq!(input.quit_key_end(b"0~q\x1b[201~"), None);
    let bytes = b"\x1b[<0;2;3Mq\x1b[B";
    let consumed = input.quit_key_end(bytes).unwrap();
    let mut pending = VecDeque::new();
    retain_probe_keys(&bytes[consumed..], &mut pending);
    assert_eq!(pending, [Event::Key(KeyCode::Down.into())]);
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

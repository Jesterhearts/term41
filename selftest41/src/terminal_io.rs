#[cfg(any(not(unix), test))]
mod console_input;
mod demo_capture;
#[cfg(unix)]
mod paste;
mod reply;
#[cfg(unix)]
mod unix_input;

use std::io;
use std::io::Stdout;
use std::io::Write;
use std::time::Duration;
use std::time::Instant;

#[cfg(not(unix))]
pub(crate) use console_input::Input;
use crossterm::cursor;
#[cfg(unix)]
use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableMouseCapture;
#[cfg(unix)]
use crossterm::event::EnableBracketedPaste;
use crossterm::event::EnableMouseCapture;
use crossterm::event::Event;
use crossterm::event::KeyEventKind;
use crossterm::event::MouseEventKind;
use crossterm::execute;
use crossterm::terminal;
use crossterm::terminal::EnterAlternateScreen;
use crossterm::terminal::LeaveAlternateScreen;
use demo_capture::capture_demo_input;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
pub(crate) use reply::Query;
#[cfg(unix)]
pub(crate) use unix_input::Input;
#[cfg(all(unix, test))]
pub(crate) use unix_input::test_terminal_input;

use crate::capabilities;
use crate::capabilities::CapabilityReport;
use crate::demo;
use crate::demo::DemoAction;
use crate::demo::DemoScreen;

impl Query {
    pub(crate) fn read(
        &self,
        input: &mut Input,
        timeout: Duration,
    ) -> io::Result<Vec<u8>> {
        input.read_reply(&self.reply, Instant::now() + timeout)
    }
}

pub struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    _restore: RestoreTerminal,
    input: Input,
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
        // On Windows, disabling mouse capture restores the input mode saved
        // when it was enabled, which was already raw.
        let _ = execute!(io::stdout(), DisableMouseCapture);
        let _ = terminal::disable_raw_mode();
        #[cfg(unix)]
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = execute!(io::stdout(), cursor::Show, LeaveAlternateScreen);
    }
}

#[cfg(windows)]
#[test]
#[ignore = "requires a fresh interactive Windows console with cooked input"]
fn windows_session_restores_cooked_input() -> io::Result<()> {
    assert!(
        !terminal::is_raw_mode_enabled()?,
        "the console must start with cooked input"
    );

    let entered_raw = TerminalSession::enter().and_then(|_session| terminal::is_raw_mode_enabled());
    let left_raw = terminal::is_raw_mode_enabled();
    // Restore cooked input even when the assertion would fail against the old
    // cleanup order.
    terminal::disable_raw_mode()?;

    assert!(entered_raw?, "the session must enable raw input");
    assert!(
        !left_raw?,
        "the session left the Windows console in raw mode"
    );
    Ok(())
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
        let query = Query::DA1;
        query.send(self.terminal.backend_mut())?;
        let deadline = Instant::now() + Duration::from_millis(250);
        let reply = self.input.read_reply(&query.reply, deadline)?;
        Ok(capabilities::parse_da1_reply(&reply).unwrap_or_else(capabilities::fallback_report))
    }

    pub fn run_demo(
        &mut self,
        selected: &demo::Demo,
        capabilities: &CapabilityReport,
        disposable: bool,
    ) -> io::Result<()> {
        let plan = demo::plan(selected.id);
        let requires_disposable = plan.screen != DemoScreen::Alternate;
        self.suspend_tui(plan.screen == DemoScreen::Primary && disposable)?;

        let mut restore = RestoreDemoModes {
            reset: None,
            mouse: false,
        };
        let out = self.terminal.backend_mut();
        if requires_disposable && !disposable {
            demo::clear_visible_screen(out)?;
            write!(
                out,
                "Run selftest41 --disposable-terminal in a fresh terminal for this demo.\r\nPress \
                 any key to return."
            )?;
            out.flush()?;
            self.wait_for_demo_dismissal()?;
        } else {
            match plan.action {
                DemoAction::Sample => {
                    let size = terminal::size()?;
                    restore.reset = plan.restore;
                    demo::render_sample(out, selected.id, capabilities, size, &mut self.input)?;
                    self.wait_for_demo_dismissal()?;
                }
                DemoAction::Capture(capture) => {
                    demo::render_capture(out, selected, &capture, &[])?;
                    out.write_all(capture.save.as_bytes())?;
                    restore.reset = plan.restore;
                    #[cfg(not(unix))]
                    if capture.console_mouse {
                        restore.mouse = true;
                        execute!(out, EnableMouseCapture)?;
                    }
                    out.write_all(capture.setup.as_bytes())?;
                    out.flush()?;
                    capture_demo_input(out, &mut self.input, selected, &capture)?;
                }
            }
        }

        restore.restore()?;
        // Disposable demos can leave the alternate screen through RIS.
        self.resume_tui(requires_disposable && disposable)
    }

    fn wait_for_demo_dismissal(&mut self) -> io::Result<()> {
        loop {
            match self.poll_event(Duration::from_secs(1))? {
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press => return Ok(()),
                Some(Event::Mouse(mouse)) if matches!(mouse.kind, MouseEventKind::Down(_)) => {
                    return Ok(());
                }
                _ => {}
            }
        }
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
        reenter_alternate: bool,
    ) -> io::Result<()> {
        let out = self.terminal.backend_mut();
        if reenter_alternate {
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

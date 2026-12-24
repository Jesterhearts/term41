use config41::Config;
use config41::ConfigReload;
use font41::FontSystem;
use renderer_sw41::StartupPresenter;
use terminal41::Terminal;
use terminal41::settings::RuntimeSettings;

use crate::session::pty_geometry;
use crate::window_host::Tab;

/// Before handoff the window thread owns the PTY. Use the presenter's
/// grid and font metrics even if fonts load while the GPU starts.
pub(crate) fn fit_startup_tab(
    tab: &Tab,
    presenter: &StartupPresenter,
    size: winit::dpi::PhysicalSize<u32>,
) -> (u32, u32) {
    let fonts = presenter.font_system();
    let (cols, rows) = presenter.grid_dimensions(size);
    let needs_resize = {
        let mut terminal = tab.terminal.lock();
        let needs_resize = !matches_grid(&terminal, cols, rows)
            || terminal.cell_width() != fonts.cell_width
            || terminal.cell_height() != fonts.cell_height;
        if !needs_resize {
            terminal.set_grapheme_fonts(fonts);
        }
        needs_resize
    };
    if needs_resize {
        resize_tab_to_grid(tab, cols, rows, fonts);
    } else {
        retry_tab_pty_size(tab);
    }
    (cols, rows)
}

pub(crate) fn resize_tab_to_grid(
    tab: &Tab,
    cols: u32,
    rows: u32,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    terminal.set_grapheme_fonts(fonts);
    let (cell_width, cell_height) = (fonts.cell_width, fonts.cell_height);
    if (terminal.cell_width(), terminal.cell_height()) != (cell_width, cell_height) {
        terminal.set_cell_dimensions(cell_width, cell_height);
    }
    // A tab can catch up after a window resize without changing grid size.
    // Preserve its scrolling margins and tab stops in that case.
    if !matches_grid(&terminal, cols, rows) {
        terminal.resize(cols, rows);
    }
    finish_tab_resize(tab, &mut terminal);
}

fn matches_grid(
    terminal: &Terminal,
    cols: u32,
    rows: u32,
) -> bool {
    let viewport = terminal.viewport();
    viewport.cols == cols && terminal41::view::total_rows(terminal.active(), viewport) == rows
}

pub(super) fn update_terminal_cell_dimensions(
    tab: &Tab,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    terminal.set_grapheme_fonts(fonts);
    let (cell_width, cell_height) = (fonts.cell_width, fonts.cell_height);
    if (terminal.cell_width(), terminal.cell_height()) == (cell_width, cell_height) {
        return;
    }
    terminal.set_cell_dimensions(cell_width, cell_height);
    finish_tab_resize(tab, &mut terminal);
}

fn finish_tab_resize(
    tab: &Tab,
    terminal: &mut Terminal,
) {
    if let Err(error) = tab.pty.resize_to(pty_geometry(terminal)) {
        warn!("could not resize PTY for tab {}: {error}", tab.id.0);
        tab.terminal_thread.wake.notify_one();
        return;
    }
    terminal.queue_resize_report();
    tab.terminal_thread.wake.notify_one();
}

pub(super) fn retry_tab_pty_size(tab: &Tab) {
    let mut terminal = tab.terminal.lock();
    if !tab.pty.is_current_geometry(pty_geometry(&terminal)) {
        finish_tab_resize(tab, &mut terminal);
    }
}

pub(crate) fn apply_tab_settings(
    tab: &Tab,
    config: &Config,
) {
    let mut terminal = tab.terminal.lock();
    let before = (terminal.viewport().cols, terminal.viewport().rows);
    apply_terminal_settings(&mut terminal, config);
    if before != (terminal.viewport().cols, terminal.viewport().rows) {
        finish_tab_resize(tab, &mut terminal);
    } else {
        tab.terminal_thread.wake.notify_one();
    }
}

fn apply_terminal_settings(
    terminal: &mut Terminal,
    config: &Config,
) {
    let settings = RuntimeSettings::from(config);
    if config.reload == ConfigReload::Confirmed
        || config.approved_limits.scrollback == Some(config.scrollback_lines)
    {
        terminal.apply_settings(settings);
    } else {
        terminal.apply_settings_preserving_scrollback(settings);
    }
}

#[cfg(test)]
#[test]
fn only_confirmed_or_explicitly_approved_limits_trim_existing_scrollback() {
    use terminal41::test_support::TestTerm;
    use terminal41::view::rendered_rows_len;

    let mut term = TestTerm::new(16, 2, 100, 16, 8);
    for i in 0..50 {
        term.process(format!("line {i}\r\n").as_bytes());
    }
    let rows = |term: &TestTerm| rendered_rows_len(term.active(), term.viewport());
    let initial_rows = rows(&term);
    assert!(initial_rows > 7);
    let mut config = Config {
        scrollback_lines: 5,
        ..Config::default()
    };
    for reload in [ConfigReload::Unconfirmed, ConfigReload::Debounced] {
        config.reload = reload;
        apply_terminal_settings(&mut term.inner, &config);
        assert_eq!(rows(&term), initial_rows);
    }
    config.approved_limits.scrollback = Some(6);
    apply_terminal_settings(&mut term.inner, &config);
    assert_eq!(rows(&term), initial_rows);
    config.approved_limits.scrollback = Some(5);
    apply_terminal_settings(&mut term.inner, &config);
    assert_eq!(rows(&term), 7);
    config.reload = ConfigReload::Confirmed;
    config.scrollback_lines = 3;
    apply_terminal_settings(&mut term.inner, &config);
    assert_eq!(rows(&term), 5);
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use parking_lot::Mutex;
    use pty_pipe41::LaunchCommand;
    use pty_pipe41::Pty;
    use pty_pipe41::PtyLaunchOptions;
    use pty_pipe41::test_support::TEST_GEOMETRY;
    use terminal41::TerminalProcessor;
    use terminal41::TerminalThread;
    use terminal41::terminal_snapshot_buffer;
    use terminal41::test_support::TestTerm;

    use super::Tab;
    use super::resize_tab_to_grid;
    use crate::window_host::TabId;

    #[test]
    fn resize_preserves_app_margins_and_tabs_when_the_grid_is_unchanged() {
        let terminal_thread = Arc::new(TerminalThread::new());
        let id = TabId(0);
        let (pty, mut writer, reader) = Pty::spawn_with_options(
            id,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(
                    [
                        "/bin/sh",
                        "-c",
                        r"printf '\033[?2048h'; read -r line; stty size",
                    ]
                    .map(std::ffi::OsString::from)
                    .into(),
                )),
                ..PtyLaunchOptions::default()
            },
            terminal_thread.wake.clone(),
            |_, _| {},
        )
        .unwrap();
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, snapshot_output) = terminal_snapshot_buffer(&mut terminal);
        let tab = Tab {
            id,
            terminal: Arc::new(Mutex::new(terminal)),
            snapshot_output: Arc::new(Mutex::new(snapshot_output)),
            pty,
            window_sync_epoch: 0,
            terminal_thread,
            route: Arc::new(crate::session::SessionRoute {
                background_header: Default::default(),
                presented: Mutex::default(),
                captured_selection: Default::default(),
                view: Mutex::new(crate::session::SessionView {
                    renderer: Arc::default(),
                    startup_redraw: None,
                }),
                exited: Default::default(),
                output_drained: Default::default(),
                output_read_failed: Default::default(),
                output_drain_timed_out: Default::default(),
                retain_on_exit: false,
                exit_status: Mutex::default(),
                reported_exit: Default::default(),
                pending_permissions: Mutex::default(),
            }),
        };
        let (effects_tx, effects_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        tab.terminal_thread.spawn(
            "resize-test".into(),
            tab.terminal.clone(),
            reader,
            publisher,
            Box::new(|| {}),
            Box::new(move |bytes| {
                let _ = output_tx.send(bytes.to_vec());
            }),
            Box::new(move |effects| {
                let _ = effects_tx.send(effects.host_bytes);
            }),
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(
            effects_rx.recv_timeout(timeout).unwrap(),
            b"\x1b[48;24;80;384;640t"
        );

        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut tab.terminal.lock(), b"\x1b[4;20r\x1b[5G\x1bH\x1b[?6h");
        let move_to_bottom_and_tab = b"\x1b[99;1H\t\x1b[6n";

        let mut fonts = font41::FontSystem::new(None, 16.0, 1);
        fonts.cell_width = 9;
        fonts.cell_height = 18;
        resize_tab_to_grid(&tab, 80, 24, &fonts);
        assert_eq!(
            effects_rx.recv_timeout(timeout).unwrap(),
            b"\x1b[48;24;80;432;720t"
        );
        let effects = processor.process_bytes(&mut tab.terminal.lock(), move_to_bottom_and_tab);
        assert_eq!(effects.host_bytes, b"\x1b[17;5R");

        resize_tab_to_grid(&tab, 100, 30, &fonts);
        assert_eq!(
            effects_rx.recv_timeout(timeout).unwrap(),
            b"\x1b[48;30;100;540;900t"
        );
        let effects = processor.process_bytes(&mut tab.terminal.lock(), move_to_bottom_and_tab);
        assert_eq!(effects.host_bytes, b"\x1b[30;5R");

        // A settings reload also runs for tabs that have not been activated.
        let config = config41::Config {
            status_line: config41::StatusLineMode::Indicator,
            ..config41::Config::default()
        };
        super::apply_tab_settings(&tab, &config);
        assert_eq!(
            effects_rx.recv_timeout(timeout).unwrap(),
            b"\x1b[48;29;100;522;900t"
        );
        writer.write(b"\n").unwrap();
        let mut output = Vec::new();
        while !output
            .windows(b"29 100\r\n".len())
            .any(|bytes| bytes == b"29 100\r\n")
        {
            output.extend(output_rx.recv_timeout(timeout).unwrap());
        }
    }
}

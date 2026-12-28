use std::sync::Arc;

use config41::Config;
#[cfg(test)]
use config41::ConfigReload;
#[cfg(test)]
use config41::ConfigSnapshot;
use font41::FontSystem;
use renderer_sw41::StartupPresenter;
use terminal41::Terminal;
use terminal41::settings::RuntimeSettings;

use crate::session::pty_geometry;
use crate::tab_transfer::StartupTabGrid;
use crate::tab_transfer::Tab;

/// Before handoff the window thread owns the PTY. Use the presenter's
/// grid and font metrics even if fonts load while the GPU starts.
pub(crate) fn fit_startup_tab(
    tab: &mut Tab,
    presenter: &StartupPresenter,
    size: winit::dpi::PhysicalSize<u32>,
) -> (u32, u32) {
    let grid = presenter.painter().grid_dimensions(size);
    fit_startup_grid(
        tab,
        grid,
        presenter.painter().fonts(),
        presenter.painter().font_state(),
    );
    grid
}

/// Fit a startup pane tab to its assigned pixel rectangle inside a split view.
pub(crate) fn fit_startup_tab_in_rect(
    tab: &mut Tab,
    presenter: &StartupPresenter,
    rect: view41::ViewRect,
) -> (u32, u32) {
    let painter = presenter.painter();
    let grid = view41::view_grid_dimensions(
        painter.fonts(),
        painter.gutter_enabled(),
        (rect.width, rect.height),
    );
    fit_startup_grid(tab, grid, painter.fonts(), painter.font_state());
    grid
}

fn fit_startup_grid(
    tab: &mut Tab,
    grid: (u32, u32),
    fonts: &FontSystem,
    font_state: &Arc<()>,
) {
    if tab
        .startup_grid
        .as_ref()
        .is_some_and(|applied| applied.is_current(grid, font_state, &tab.pty))
    {
        return;
    }

    let mut terminal = tab.terminal.lock();
    let outcome = view41::sync_view_grid(&mut terminal, &tab.pty, grid, fonts);
    handle_sync_outcome(tab, outcome);
    tab.startup_grid = Some(StartupTabGrid {
        grid,
        fonts: font_state.clone(),
        terminal: terminal.grid_metrics_stamp(),
        pty: pty_geometry(&terminal),
    });
}

pub(crate) fn resize_tab_to_grid(
    tab: &Tab,
    cols: u32,
    rows: u32,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    let outcome = view41::sync_view_grid(&mut terminal, &tab.pty, (cols, rows), fonts);
    handle_sync_outcome(tab, outcome);
}

pub(super) fn update_terminal_cell_dimensions(
    tab: &Tab,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    let outcome = view41::sync_view_cell_dimensions(&mut terminal, &tab.pty, fonts);
    handle_sync_outcome(tab, outcome);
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

pub(super) fn retry_tab_pty_size(
    tab: &Tab,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    let outcome = view41::retry_view_pty_size(&mut terminal, &tab.pty, fonts);
    handle_sync_outcome(tab, outcome);
}

fn handle_sync_outcome(
    tab: &Tab,
    outcome: view41::ViewSyncOutcome,
) {
    match outcome {
        view41::ViewSyncOutcome::Unchanged => {}
        view41::ViewSyncOutcome::Resized => {
            tab.terminal_thread.wake.notify_one();
        }
        view41::ViewSyncOutcome::ResizeFailed(error) => {
            warn!("could not resize PTY for tab {}: {error}", tab.id.0);
            tab.terminal_thread.wake.notify_one();
        }
    }
}

pub(crate) fn apply_tab_settings(
    tab: &Tab,
    config: &Config,
    allow_scrollback_trim: bool,
) {
    let mut terminal = tab.terminal.lock();
    let before = (terminal.viewport().cols, terminal.viewport().rows);
    apply_terminal_settings(&mut terminal, config, allow_scrollback_trim);
    if before != (terminal.viewport().cols, terminal.viewport().rows) {
        finish_tab_resize(tab, &mut terminal);
    } else {
        tab.terminal_thread.wake.notify_one();
    }
}

fn apply_terminal_settings(
    terminal: &mut Terminal,
    config: &Config,
    allow_scrollback_trim: bool,
) {
    let settings = RuntimeSettings::from(config);
    if allow_scrollback_trim {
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
    let mut config = ConfigSnapshot::from(Config {
        scrollback_lines: 5,
        ..Config::default()
    });
    for reload in [ConfigReload::Unconfirmed, ConfigReload::Debounced] {
        config.reload = reload;
        apply_terminal_settings(&mut term.inner, &config, config.allows_scrollback_trim());
        assert_eq!(rows(&term), initial_rows);
    }
    config.approved_limits.scrollback = Some(6);
    apply_terminal_settings(&mut term.inner, &config, config.allows_scrollback_trim());
    assert_eq!(rows(&term), initial_rows);
    config.approved_limits.scrollback = Some(5);
    apply_terminal_settings(&mut term.inner, &config, config.allows_scrollback_trim());
    assert_eq!(rows(&term), 7);
    config.reload = ConfigReload::Confirmed;
    Arc::make_mut(&mut config.settings).scrollback_lines = 3;
    apply_terminal_settings(&mut term.inner, &config, config.allows_scrollback_trim());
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
    use super::fit_startup_grid;
    use super::pty_geometry;
    use super::resize_tab_to_grid;
    use crate::renderer::test_support::test_tab_pty;
    use crate::window_host::ViewId;

    #[test]
    fn startup_redraw_reuses_the_grid_while_the_terminal_is_busy() {
        let (mut tab, _endpoint, _reader) = test_tab_pty(ViewId(0), "exec cat");
        let fonts = font41::FontSystem::embedded(16.0, 1);
        let font_state = Arc::default();
        let grid = (80, 24);
        fit_startup_grid(&mut tab, grid, &fonts, &font_state);

        let terminal = tab.terminal.clone();
        let held = terminal.lock();
        let (done, result) = mpsc::channel();
        let redraw = std::thread::spawn(move || {
            fit_startup_grid(&mut tab, grid, &fonts, &font_state);
            done.send(()).unwrap();
        });
        let completed = result.recv_timeout(Duration::from_secs(2));
        drop(held);
        redraw.join().unwrap();
        assert!(completed.is_ok());
    }

    #[test]
    fn startup_grid_refits_after_live_changes_and_retries_pty_size() {
        let (mut tab, _endpoint, _reader) = test_tab_pty(ViewId(0), "exec cat");
        let fonts = font41::FontSystem::embedded(16.0, 1);
        let font_state = Arc::default();
        let grid = (80, 24);
        fit_startup_grid(&mut tab, grid, &fonts, &font_state);

        // A VT status line keeps the total grid but changes the PTY text area.
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut tab.terminal.lock(), b"\x1b[2$~");
        fit_startup_grid(&mut tab, grid, &fonts, &font_state);
        let applied = pty_geometry(&tab.terminal.lock());
        assert_eq!((applied.cols, applied.rows), (80, 23));
        assert!(tab.pty.is_current_geometry(applied));

        tab.terminal.lock().resize(40, 10);
        fit_startup_grid(&mut tab, grid, &fonts, &font_state);
        assert_eq!(pty_geometry(&tab.terminal.lock()), applied);

        // The font resolver can change independently of the cell dimensions.
        let mut new_fonts = font41::FontSystem::embedded(20.0, 1);
        new_fonts
            .set_cell_dimensions(fonts.cell_width(), fonts.cell_height())
            .unwrap();
        let before = tab.terminal.lock().grid_metrics_stamp();
        let new_font_state = Arc::default();
        fit_startup_grid(&mut tab, grid, &new_fonts, &new_font_state);
        assert!(!before.is_current());
        assert_eq!(pty_geometry(&tab.terminal.lock()), applied);

        view41::sync::sync_font_coverage(&mut tab.terminal.lock(), &fonts);
        let before = tab.terminal.lock().grid_metrics_stamp();
        fit_startup_grid(&mut tab, grid, &new_fonts, &new_font_state);
        assert!(!before.is_current());

        tab.pty
            .resize_to(pty_pipe41::PtyGeometry {
                cols: 40,
                rows: 10,
                ..applied
            })
            .unwrap();
        fit_startup_grid(&mut tab, grid, &new_fonts, &new_font_state);
        assert!(tab.pty.is_current_geometry(applied));
    }

    #[test]
    fn resize_preserves_app_margins_and_tabs_when_the_grid_is_unchanged() {
        let terminal_thread = Arc::new(TerminalThread::new());
        let id = ViewId(0);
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
        let tab = Tab::new(
            id,
            Arc::new(Mutex::new(terminal)),
            Arc::new(Mutex::new(snapshot_output)),
            terminal_thread,
            pty,
            None,
            Arc::new(crate::session::SessionRoute::new(Arc::default(), false)),
        );
        let (effects_tx, effects_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        tab.terminal_thread
            .spawn(terminal41::TerminalTaskSpec {
                name: "resize-test".into(),
                terminal: tab.terminal.clone(),
                pty_reader: reader,
                snapshot_publisher: publisher,
                snapshot_ready: Box::new(|| {}),
                tee_read: Box::new(move |bytes| {
                    let _ = output_tx.send(bytes.to_vec());
                }),
                deliver_effects: Box::new(move |effects| {
                    let _ = effects_tx.send(effects.host_bytes);
                }),
                output_drained: Box::new(|_| {}),
            })
            .unwrap();
        let timeout = Duration::from_secs(5);
        assert_eq!(
            effects_rx.recv_timeout(timeout).unwrap(),
            b"\x1b[48;24;80;384;640t"
        );

        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut tab.terminal.lock(), b"\x1b[4;20r\x1b[5G\x1bH\x1b[?6h");
        let move_to_bottom_and_tab = b"\x1b[99;1H\t\x1b[6n";

        let mut fonts = font41::FontSystem::new(None, 16.0, 1);
        fonts.set_cell_dimensions(9, 18).unwrap();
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
        super::apply_tab_settings(&tab, &config, false);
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

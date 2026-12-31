use config41::Config;
use font41::FontSystem;
use terminal41::Terminal;
use terminal41::settings::RuntimeSettings;

use crate::session::pty_geometry;
use crate::window_host::PaneSession;

pub(crate) fn resize_tab_to_grid(
    tab: &PaneSession,
    cols: u32,
    rows: u32,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    let outcome = view41::sync_view_grid(&mut terminal, &tab.pty, (cols, rows), fonts);
    handle_sync_outcome(tab, outcome);
}

pub(crate) fn update_terminal_cell_dimensions(
    tab: &PaneSession,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    let outcome = view41::sync_view_cell_dimensions(&mut terminal, &tab.pty, fonts);
    handle_sync_outcome(tab, outcome);
}

fn finish_tab_resize(
    tab: &PaneSession,
    terminal: &mut Terminal,
) {
    if let Err(error) = tab.pty.resize_to(pty_geometry(terminal)) {
        warn!("could not resize PTY for tab {}: {error}", tab.id.0);
        tab.wake_terminal();
        return;
    }
    terminal.queue_resize_report();
    tab.wake_terminal();
}

pub(crate) fn retry_tab_pty_size(
    tab: &PaneSession,
    fonts: &FontSystem,
) {
    let mut terminal = tab.terminal.lock();
    let outcome = view41::retry_view_pty_size(&mut terminal, &tab.pty, fonts);
    handle_sync_outcome(tab, outcome);
}

fn handle_sync_outcome(
    tab: &PaneSession,
    outcome: view41::ViewSyncOutcome,
) {
    match outcome {
        view41::ViewSyncOutcome::Unchanged => {}
        view41::ViewSyncOutcome::Resized => {
            tab.wake_terminal();
        }
        view41::ViewSyncOutcome::ResizeFailed(error) => {
            warn!("could not resize PTY for tab {}: {error}", tab.id.0);
            tab.wake_terminal();
        }
    }
}

pub(crate) fn apply_tab_settings(
    tab: &PaneSession,
    config: &Config,
    allow_scrollback_trim: bool,
) {
    let approved_trim_limit = allow_scrollback_trim.then_some(config.scrollback_lines);
    apply_tab_settings_for_pane(tab, config, approved_trim_limit, false);
}

pub(crate) fn apply_tab_permissions(
    tab: &PaneSession,
    config: &Config,
    is_split: bool,
) {
    let mut permissions = config.feature_permissions.clone();
    permissions.host_resize &= !is_split;
    tab.terminal.lock().set_feature_permissions(permissions);
}

pub(crate) fn apply_tab_settings_for_pane(
    tab: &PaneSession,
    config: &Config,
    approved_trim_limit: Option<u32>,
    is_split: bool,
) {
    let allow_host_resize = config.feature_permissions.host_resize && !is_split;
    let mut terminal = tab.terminal.lock();
    let before = (terminal.viewport().cols, terminal.viewport().rows);
    apply_terminal_settings(&mut terminal, config, approved_trim_limit);
    if terminal.pane().protocol.feature_permissions.host_resize != allow_host_resize {
        terminal.with_pane_mut(|pane| {
            pane.protocol.feature_permissions.host_resize = allow_host_resize;
        });
    }
    if before != (terminal.viewport().cols, terminal.viewport().rows) {
        finish_tab_resize(tab, &mut terminal);
    } else {
        tab.wake_terminal();
    }
}

fn apply_terminal_settings(
    terminal: &mut Terminal,
    config: &Config,
    approved_trim_limit: Option<u32>,
) {
    let mut settings = RuntimeSettings::from(config);
    if let Some(approved) = approved_trim_limit {
        settings.scrollback_lines = settings.scrollback_lines.max(approved);
        terminal.apply_settings(settings);
    } else {
        terminal.apply_settings_preserving_scrollback(settings);
    }
}

#[cfg(test)]
#[test]
fn apply_terminal_settings_trims_existing_scrollback_only_when_allowed() {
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
    apply_terminal_settings(&mut term.inner, &config, None);
    assert_eq!(rows(&term), initial_rows);

    apply_terminal_settings(&mut term.inner, &config, Some(config.scrollback_lines));
    assert_eq!(rows(&term), 7);

    config.scrollback_lines = 3;
    apply_terminal_settings(&mut term.inner, &config, Some(config.scrollback_lines));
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

    use super::PaneSession;
    use super::resize_tab_to_grid;
    use crate::window_host::ViewId;

    #[test]
    fn resize_preserves_app_margins_and_tabs_when_the_grid_is_unchanged() {
        let terminal_thread = Arc::new(TerminalThread::new());
        let id = ViewId(0);
        let (pty, writer, reader) = Pty::spawn_with_options(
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
        let mut tab = PaneSession::new(
            id,
            Arc::new(Mutex::new(terminal)),
            Arc::new(Mutex::new(snapshot_output)),
            terminal_thread,
            pty,
            writer,
            None,
            crate::output_recording::RecorderControl::new(),
            Default::default(),
            Arc::new(crate::session::SessionRoute::new(Arc::default(), false)),
        );
        let (effects_tx, effects_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        tab.terminal_worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "resize-test".into(),
                terminal: tab.terminal.raw_arc().clone(),
                pty_reader: reader,
                snapshot_publisher: publisher,
                input_mirror_publisher: tab.terminal.publisher(),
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
        tab.writer.write(b"\n").unwrap();
        let mut output = Vec::new();
        while !output
            .windows(b"29 100\r\n".len())
            .any(|bytes| bytes == b"29 100\r\n")
        {
            output.extend(output_rx.recv_timeout(timeout).unwrap());
        }
    }
}

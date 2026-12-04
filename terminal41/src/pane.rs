use std::io;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::thread::Thread;

use config41::Config;
use font41::FontSystem;
pub use pty_pipe41::ChildEnvironment;
#[cfg(target_os = "linux")]
use pty_pipe41::PollingPty;
use pty_pipe41::Pty;
use pty_pipe41::PtyReader;
use pty_pipe41::PtyWriter;

use crate::Terminal;
use crate::iterm_features::term_features;
use crate::settings::RuntimeSettings;

/// Initial grid and child launch parameters.
pub struct PaneRequest {
    /// Terminal grid width in cells.
    pub cols: u32,
    /// Includes the status row when it is visible.
    pub rows: u32,
    /// With no directory, local launches use the host's current directory and
    /// forwarded launches use the PTY's default.
    pub cwd: Option<PathBuf>,
    /// Program and arguments, or `None` to launch the default shell.
    pub command: Option<Vec<String>>,
    /// Caller environment, or `None` to inherit the local host's.
    pub environment: Option<ChildEnvironment>,
}

/// Physical dimensions of a terminal cell, independent of any font.
#[derive(Debug, Clone, Copy)]
pub struct CellSize {
    pub width_px: NonZeroU32,
    pub height_px: NonZeroU32,
}

/// A terminal and its live PTY. The host decides when to start processing.
pub struct SpawnedPane {
    pub terminal: Terminal,
    pub pty: Pty,
    pub writer: PtyWriter,
    pub reader: PtyReader,
}

/// Start a local pane using the frontend's font metrics and width resolver.
/// `data_thread` must be the worker that processes PTY output. The exit
/// callback may run before this function returns, independently of output.
pub fn spawn_pane(
    request: PaneRequest,
    config: &Config,
    fonts: &FontSystem,
    data_thread: Arc<OnceLock<Thread>>,
    on_child_exit: impl FnOnce() + Send + 'static,
) -> io::Result<SpawnedPane> {
    let cell_size = CellSize {
        width_px: NonZeroU32::new(fonts.cell_width).unwrap_or(NonZeroU32::MIN),
        height_px: NonZeroU32::new(fonts.cell_height).unwrap_or(NonZeroU32::MIN),
    };
    let mut terminal = pane_terminal(&request, config, cell_size);
    let viewport = terminal.viewport();
    let (pty, writer, reader) = tracing::debug_span!("spawn_pty").in_scope(|| {
        Pty::spawn(
            viewport.cols,
            viewport.rows,
            cell_size.width_px.get(),
            cell_size.height_px.get(),
            Some(term_features(&config.feature_permissions)),
            request.command,
            config.shell_integration.hooks || config.command_editor.enabled,
            request.cwd,
            request.environment,
            data_thread,
            on_child_exit,
        )
    })?;

    terminal.apply_settings(RuntimeSettings::from(config));
    terminal.set_grapheme_fonts(fonts);

    Ok(SpawnedPane {
        terminal,
        pty,
        writer,
        reader,
    })
}

/// Start a Linux pane with supplied physical cell dimensions and Unicode
/// grapheme widths. The caller drives the PTY and observes child exit.
#[cfg(target_os = "linux")]
pub fn spawn_polling_pane(
    request: PaneRequest,
    config: &Config,
    cell_size: CellSize,
) -> io::Result<(Terminal, PollingPty)> {
    let mut terminal = pane_terminal(&request, config, cell_size);
    let viewport = terminal.viewport();
    let pty = PollingPty::spawn(
        viewport.cols,
        viewport.rows,
        cell_size.width_px.get(),
        cell_size.height_px.get(),
        Some(term_features(&config.feature_permissions)),
        request.command,
        config.shell_integration.hooks || config.command_editor.enabled,
        request.cwd,
        request.environment,
    )?;
    terminal.apply_settings(RuntimeSettings::from(config));
    Ok((terminal, pty))
}

fn pane_terminal(
    request: &PaneRequest,
    config: &Config,
    cell_size: CellSize,
) -> Terminal {
    // A pane on the alternate screen reports no scrollback; use the configured
    // budget.
    Terminal::new(
        request.cols,
        request.rows,
        config.scrollback_lines,
        config.status_line,
        config.feature_permissions.clone(),
        config.limits,
        cell_size.height_px.get(),
        cell_size.width_px.get(),
        config.palette.clone(),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;

    use parking_lot::Mutex;

    use super::*;
    use crate::TerminalThread;
    use crate::terminal_snapshot_buffer;

    #[test]
    fn pane_publishes_final_output_when_processing_starts_after_child_exit() {
        let config = Config {
            status_line: config41::StatusLineMode::Indicator,
            ..Config::default()
        };
        let fonts = FontSystem::new(None, 16.0, 1);
        let worker = TerminalThread::new();
        let (exit_tx, exit_rx) = mpsc::channel();
        let SpawnedPane {
            mut terminal,
            pty,
            writer: _writer,
            reader,
        } = spawn_pane(
            PaneRequest {
                cols: 80,
                rows: 24,
                cwd: Some(PathBuf::from("/")),
                command: Some(
                    [
                        "/bin/sh",
                        "-c",
                        r#"printf '%s %s %s ' "$TERM41_PANE_TEST" "$PWD" "$TERM"; stty size; exit 23"#,
                    ]
                    .map(String::from)
                    .into(),
                ),
                environment: Some(
                    ChildEnvironment::new([
                        ("PATH".into(), "/usr/bin:/bin".into()),
                        ("TERM41_PANE_TEST".into(), "caller".into()),
                    ])
                    .unwrap(),
                ),
            },
            &config,
            &fonts,
            worker.thread_handle.clone(),
            move || {
                exit_tx.send(()).unwrap();
            },
        )
        .unwrap();

        let timeout = Duration::from_secs(5);
        exit_rx.recv_timeout(timeout).unwrap();
        assert_eq!(
            pty.child_status().unwrap().as_ref().unwrap().exit_code(),
            23
        );

        let (publisher, mut output) = terminal_snapshot_buffer(&mut terminal);
        let (redraw_tx, redraw_rx) = mpsc::sync_channel(1);
        worker.spawn(
            "pane-startup-test".into(),
            Arc::new(Mutex::new(terminal)),
            reader,
            Arc::new(OnceLock::new()),
            publisher,
            Some(Box::new(move || {
                let _ = redraw_tx.try_send(());
            })),
            Box::new(|_| {}),
            Box::new(|_| {}),
        );

        let deadline = Instant::now() + timeout;
        loop {
            redraw_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("startup snapshots did not contain the child's final output");
            let frame = output.read();
            let text: String = frame.rows[0]
                .cells
                .iter()
                .map(|cell| cell.as_str())
                .collect();
            // The terminal has 24 rows, but stty must see only the 23 text
            // rows.
            if text.trim_end() == "caller / xterm-256color 23 80" {
                assert_eq!(frame.total_rows, 24);
                assert_eq!(frame.status_line_row, Some(23));
                break;
            }
        }
    }
}

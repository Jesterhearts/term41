//! Terminal session construction.
//!
//! A session is one PTY, one [`Terminal`], one terminal thread, and the two
//! halves the application keeps them in: a [`Tab`], owned by the render
//! thread, and an [`InputEndpoint`], owned by the window thread. Both new
//! windows and new tabs use this setup.

use std::io;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;

use commands41::CommandEditor;
use config41::Config;
use font41::FontSystem;
use parking_lot::Mutex;
use terminal41::TerminalThread;
use terminal41::pane::ChildEnvironment;
use terminal41::pane::PaneRequest;
use terminal41::pane::SpawnedPane;
use terminal41::pane::spawn_pane;

use crate::app::WindowProxy;
use crate::output_recording::RecorderControl;
use crate::window_host::InputEndpoint;
use crate::window_host::Tab;
use crate::window_host::TabId;
use crate::window_host::WindowMessage;
use crate::window_host::resolve_immediate_requests;

pub(crate) type LaunchEnvironment = Arc<ChildEnvironment>;

pub(crate) fn next_tab_id() -> TabId {
    static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(0);
    TabId(NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed))
}

/// Everything that differs between one session and the next.
pub(crate) struct SessionRequest {
    pub(crate) id: TabId,
    pub(crate) pane: PaneRequest,
    pub(crate) window_sync_epoch: u64,
    /// Invoked from the terminal thread when output arrives, so the startup
    /// presenter can redraw before the GPU renderer exists.
    pub(crate) startup_redraw: Option<Box<dyn Fn() + Send + Sync>>,
}

/// A live session, split by the thread that owns each half.
pub(crate) struct Session {
    pub(crate) tab: Tab,
    pub(crate) endpoint: InputEndpoint,
    /// Start processing once the window thread can route replies and the
    /// terminal has its initial view visibility.
    pub(crate) start_terminal: Box<dyn FnOnce() + Send>,
}

/// Spawn the PTY and its child, and prepare the terminal and its worker.
pub(crate) fn spawn_session(
    request: SessionRequest,
    config: &Config,
    fonts: &FontSystem,
    render_thread_handle: Arc<OnceLock<Thread>>,
    proxy: WindowProxy,
    child_exit_tx: mpsc::Sender<TabId>,
) -> io::Result<Session> {
    let SessionRequest {
        id,
        pane,
        window_sync_epoch,
        startup_redraw,
    } = request;
    // Create the terminal thread handle before spawning the PTY so the PTY
    // reader can unpark the terminal thread once it starts.
    let terminal_thread = Arc::new(TerminalThread::new());
    let terminal_thread_handle = terminal_thread.thread_handle.clone();

    let exit_waker = render_thread_handle.clone();
    let SpawnedPane {
        mut terminal,
        pty,
        writer,
        reader: pty_reader,
    } = spawn_pane(
        pane,
        config,
        fonts,
        terminal_thread_handle.clone(),
        move || notify_child_exit(id, &child_exit_tx, &exit_waker),
    )?;

    let (snapshot_publisher, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal);
    let snapshot_output = Arc::new(Mutex::new(snapshot_output));
    let terminal = Arc::new(Mutex::new(terminal));
    let recorder = RecorderControl::new();
    let clipboard = Arc::new(Mutex::new(clip41::Clipboard::new()));

    let record_output = recorder.clone();
    let output_clipboard = clipboard.clone();
    let worker = Arc::downgrade(&terminal_thread);
    let worker_terminal = terminal.clone();
    let start_terminal = Box::new(move || {
        let Some(worker) = worker.upgrade() else {
            return;
        };
        worker.spawn(
            format!("terminal-{}", id.0),
            worker_terminal,
            pty_reader,
            render_thread_handle,
            snapshot_publisher,
            startup_redraw,
            Box::new(move |bytes| {
                crate::perf_ctrl_c::observe_pty_output(id, bytes);
                record_output.write_chunk(bytes);
            }),
            Box::new(move |mut effects| {
                // Keep clipboard work in the local host and apply it before
                // queuing the replies, so PTY output cannot outrun a slow
                // clipboard.
                if !effects.immediate_clipboard_requests.is_empty() {
                    effects.host_bytes = resolve_immediate_requests(
                        &mut output_clipboard.lock(),
                        effects.host_bytes,
                        std::mem::take(&mut effects.immediate_clipboard_requests),
                    );
                    if effects.is_empty() {
                        return;
                    }
                }
                proxy.send_event(WindowMessage::ApplyTerminalEffects {
                    tab_id: id,
                    effects,
                });
            }),
        );
    });

    Ok(Session {
        start_terminal,
        endpoint: InputEndpoint {
            snapshot_output: snapshot_output.clone(),
            terminal: terminal.clone(),
            terminal_thread: terminal_thread_handle,
            writer,
            clipboard,
            recorder,
            command_editor: CommandEditor::new(),
            shell_editing: Default::default(),
        },
        tab: Tab {
            id,
            terminal,
            snapshot_output,
            pty,
            window_sync_epoch,
            terminal_thread,
        },
    })
}

fn notify_child_exit(
    id: TabId,
    child_exit_tx: &mpsc::Sender<TabId>,
    render_thread_handle: &OnceLock<Thread>,
) {
    if child_exit_tx.send(id).is_ok() {
        crate::unpark_thread_if_started(render_thread_handle);
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use super::*;

    #[test]
    fn child_exit_wakes_renderer_with_the_tab_id() {
        let (exit_tx, exit_rx) = mpsc::channel();
        let (observed_tx, observed_rx) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let renderer = thread::spawn(move || {
            let deadline = Instant::now() + timeout * 2;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return;
                }
                thread::park_timeout(remaining);
                if let Ok(id) = exit_rx.try_recv() {
                    observed_tx.send(id).unwrap();
                    return;
                }
            }
        });

        let renderer_handle = OnceLock::from(renderer.thread().clone());
        notify_child_exit(TabId(42), &exit_tx, &renderer_handle);

        assert_eq!(observed_rx.recv_timeout(timeout).unwrap(), TabId(42));
        renderer.join().unwrap();
    }
}

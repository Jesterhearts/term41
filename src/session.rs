//! Terminal session construction.
//!
//! A session is one PTY, one [`Terminal`], one terminal thread, and the two
//! halves the application keeps them in: a [`Tab`], owned by the render
//! thread, and an [`InputEndpoint`], owned by the window thread. Both new
//! windows and new tabs use this setup.

use std::io;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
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
use crate::unpark_thread_if_started;
use crate::window_host::InputEndpoint;
use crate::window_host::Tab;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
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
}

/// The terminal and child watcher outlive changes in render ownership.
pub(crate) struct SessionRoute {
    pub(crate) view: Mutex<SessionView>,
    pub(crate) exited: AtomicBool,
}

pub(crate) struct SessionView {
    pub(crate) renderer: Arc<OnceLock<Thread>>,
    pub(crate) startup_redraw: Option<WindowProxy>,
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
    startup_redraw: bool,
) -> io::Result<Session> {
    let SessionRequest {
        id,
        pane,
        window_sync_epoch,
    } = request;
    // Create the terminal thread handle before spawning the PTY so the PTY
    // reader can unpark the terminal thread once it starts.
    let terminal_thread = Arc::new(TerminalThread::new());
    let terminal_thread_handle = terminal_thread.thread_handle.clone();
    let route = Arc::new(SessionRoute {
        view: Mutex::new(SessionView {
            renderer: render_thread_handle,
            startup_redraw: startup_redraw.then(|| proxy.clone()),
        }),
        exited: AtomicBool::new(false),
    });

    let child_route = route.clone();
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
        move || notify_child_exit(&child_route),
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
    let snapshot_route = route.clone();
    let start_terminal = Box::new(move || {
        let Some(worker) = worker.upgrade() else {
            return;
        };
        worker.spawn(
            format!("terminal-{}", id.0),
            worker_terminal,
            pty_reader,
            snapshot_publisher,
            Box::new(move || {
                let view = snapshot_route.view.lock();
                if let Some(proxy) = &view.startup_redraw {
                    proxy.send_event(WindowMessage::RequestStartupRedraw);
                }
                unpark_thread_if_started(&view.renderer);
            }),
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
                proxy.send_tab_event(id, TabMessage::TerminalEffects(effects));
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
            route: route.clone(),
        },
        tab: Tab {
            id,
            terminal,
            snapshot_output,
            pty,
            window_sync_epoch,
            terminal_thread,
            route,
        },
    })
}

fn notify_child_exit(route: &SessionRoute) {
    route.exited.store(true, Ordering::Release);
    unpark_thread_if_started(&route.view.lock().renderer);
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use super::*;

    #[test]
    fn child_exit_wakes_current_renderer() {
        let (observed_tx, observed_rx) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let route = Arc::new(SessionRoute {
            view: Mutex::new(SessionView {
                renderer: Arc::new(OnceLock::new()),
                startup_redraw: None,
            }),
            exited: AtomicBool::new(false),
        });
        let render_route = route.clone();
        let renderer = thread::spawn(move || {
            let deadline = Instant::now() + timeout * 2;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return;
                }
                thread::park_timeout(remaining);
                if render_route.exited.load(Ordering::Acquire) {
                    observed_tx.send(()).unwrap();
                    return;
                }
            }
        });

        route.view.lock().renderer = Arc::new(OnceLock::from(renderer.thread().clone()));
        notify_child_exit(&route);

        observed_rx.recv_timeout(timeout).unwrap();
        renderer.join().unwrap();
    }
}

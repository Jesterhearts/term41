#![allow(clippy::too_many_arguments)]

//! PTY process plumbing for `term41`.
//!
//! Spawns a child process under `portable-pty`, splits the master side into
//! read/write/control handles, and pumps output into a bounded ring buffer so
//! huge bursts of PTY output cannot grow memory without limit.

use std::ffi::OsString;
use std::io;
use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::thread::Thread;

use cueue::cueue;
use portable_pty::ChildKiller;
use portable_pty::CommandBuilder;
use portable_pty::MasterPty;
use portable_pty::PtySize;
use portable_pty::native_pty_system;

#[macro_use]
extern crate log;

/// Maximum number of bytes read from the PTY in one pump iteration.
pub const MAX_READ_CHUNK: usize = 64 * 1024;
// Keep PTY read-ahead modest so interactive control input (Ctrl+C, etc.)
// doesn't end up visually stuck behind tens of megabytes of already-buffered
// output during huge bursts like `cat bigfile`.
/// Maximum bytes buffered between the PTY pump thread and terminal thread.
pub const MAX_BUFFER: usize = MAX_READ_CHUNK * 2; // 128 KB

/// Read half of a PTY connection. Owns the cueue ring-buffer consumer and the
/// coalesce flag shared with the pump thread. Lives on the terminal thread so
/// PTY data can be drained and parsed without touching the render thread.
pub struct PtyReader {
    rx: cueue::Reader<u8>,
    pump_thread: Thread,
    stop_pump: Arc<AtomicBool>,
    /// Coalesce flag shared with the pty-reader thread. The reader
    /// only unparks the consumer thread on the false→true transition, so
    /// a burst of reads produces a single wakeup instead of one per read.
    /// The consumer clears it at the top of its drain.
    pending_read: Arc<AtomicBool>,
}

impl PtyReader {
    /// Release the coalesce flag so the reader thread is free to unpark us
    /// again. Call at the top of a drain — if the reader races us during the
    /// drain, we see its data in the ring this pass, and its wakeup
    /// re-enters us cleanly next pass.
    pub fn clear_pending(&self) {
        self.pending_read.store(false, Ordering::Release);
    }

    /// Non-blocking read of bytes received from the PTY. Returns 0 when no
    /// data is currently available.
    pub fn read(
        &mut self,
        buf: &mut [u8],
    ) -> usize {
        let data = self
            .rx
            .limited_read_chunk(buf.len().min(MAX_READ_CHUNK) as u64);
        let read_len = data.len();
        buf[..read_len].copy_from_slice(data);
        self.rx.commit();
        if read_len != 0 {
            self.pump_thread.unpark();
        }
        read_len
    }
}

impl Drop for PtyReader {
    fn drop(&mut self) {
        // This wakes a full-buffer wait. A native read already in progress
        // returns when the PTY yields data or closes during child teardown.
        self.stop_pump.store(true, Ordering::Release);
        self.pump_thread.unpark();
    }
}

/// Write half of a PTY connection. Keeps the master fd (for resize), the
/// child killer (for cleanup). Lives on the render thread.
pub struct Pty {
    master: Box<dyn MasterPty + Send>,
    child_killer: Box<dyn ChildKiller>,
    _hooks: Option<hooks41::InstalledHooks>,
}

/// Input half of a PTY connection. Lives on the window thread so user input
/// can be forwarded to the child process without cross-thread locking.
pub struct PtyWriter {
    writer: Box<dyn Write + Send>,
}

impl Pty {
    /// Spawns a child process in a new PTY with the given grid size. Returns
    /// the resize/child-control half (`Pty`), the write half (`PtyWriter`),
    /// and the read half (`PtyReader`).
    ///
    /// When `command` is `Some`, the first element is the program and the rest
    /// are its arguments; otherwise the user's default shell is launched.
    /// When `environment` is `Some`, use those variables instead of inheriting
    /// this process's environment, before applying terminal and hook settings.
    ///
    /// `data_thread` is the thread that consumes PTY output (the terminal
    /// thread). The PTY pump thread unparks it when new data arrives.
    ///
    /// `render_thread` is used by the child-watcher thread to unpark the
    /// render loop when the child process exits.
    pub fn spawn<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<String>>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        data_thread: Arc<OnceLock<Thread>>,
        render_thread: Arc<OnceLock<Thread>>,
        child_exit_tx: mpsc::Sender<TabId>,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        let start_time = std::time::Instant::now();

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(pty_size(cols, rows, cell_width, cell_height))
            .map_err(io::Error::other)?;

        let (mut cmd, hooks) = shell_command(command, shell_hooks, environment)?;
        cmd.env("TERM", "xterm-256color");
        // Advertise iTerm2 in TERM_PROGRAM so clients that gate inline-image
        // output on a hardcoded allowlist (viu, chafa, rich, etc.) emit the
        // iTerm2 OSC 1337 protocol — which we now implement. The app
        // would otherwise fall back to half-blocks even though we could
        // render full images.
        cmd.env("TERM_PROGRAM", "iTerm.app");
        cmd.env("TERM_PROGRAM_VERSION", "3.5.0");
        if let Some(features) = term_features {
            cmd.env("TERM_FEATURES", features);
        }
        // A forwarded launch with no cwd must not pick up the master's cwd.
        if let Some(dir) = cwd {
            cmd.cwd(dir);
        } else if environment.is_none()
            && let Ok(dir) = std::env::current_dir()
        {
            cmd.cwd(dir);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        // Drop our handle on the slave so the child is the only side keeping
        // it open; that way closing the master at shutdown delivers SIGHUP
        // (or the ConPTY equivalent) cleanly.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let writer = pair.master.take_writer().map_err(io::Error::other)?;
        #[cfg(unix)]
        debug!(
            "Spawned child with PID {:?}, PTY master fd {:?}.",
            child.process_id(),
            pair.master.as_raw_fd(),
        );
        #[cfg(not(unix))]
        debug!("Spawned child with PID {:?}.", child.process_id());

        let (read_tx, rx) = cueue(MAX_BUFFER)?;
        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();

        // The pump thread unparks the data consumer (terminal thread) when
        // new bytes arrive.
        let pump = thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                pump_reader(
                    start_time,
                    reader,
                    read_tx,
                    data_thread,
                    pump_pending_read,
                    pump_stop,
                );
            })
            .map_err(io::Error::other)?;
        let pty_reader = PtyReader {
            rx,
            pump_thread: pump.thread().clone(),
            stop_pump,
            pending_read,
        };

        // The child watcher unparks the render thread so it can handle the
        // tab close.
        let child_killer = child.clone_killer();
        thread::Builder::new()
            .name("child-watcher".into())
            .spawn(move || {
                let _ = child.wait();
                if child_exit_tx.send(tab_id).is_ok()
                    && let Some(thread) = render_thread.get()
                {
                    thread.unpark();
                }
            })
            .map_err(io::Error::other)?;

        Ok((
            Self {
                master: pair.master,
                child_killer,
                _hooks: hooks,
            },
            PtyWriter { writer },
            pty_reader,
        ))
    }

    /// Notify the PTY of a terminal resize.
    pub fn resize(
        &self,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) {
        let _ = self
            .master
            .resize(pty_size(cols, rows, cell_width, cell_height));
    }
}

fn pty_size(
    cols: u32,
    rows: u32,
    cell_width: u32,
    cell_height: u32,
) -> PtySize {
    // The native winsize fields are 16-bit. Clamp oversized dimensions
    // so they cannot wrap around to a smaller size.
    let max = u32::from(u16::MAX);
    PtySize {
        rows: rows.min(max) as u16,
        cols: cols.min(max) as u16,
        pixel_width: cols.saturating_mul(cell_width).min(max) as u16,
        pixel_height: rows.saturating_mul(cell_height).min(max) as u16,
    }
}

fn shell_command(
    command: Option<Vec<String>>,
    shell_hooks: bool,
    environment: Option<&[(OsString, OsString)]>,
) -> io::Result<(CommandBuilder, Option<hooks41::InstalledHooks>)> {
    let explicit_command = command.filter(|argv| !argv.is_empty());
    let use_hooks = shell_hooks && explicit_command.is_none();
    let mut builder = match explicit_command {
        Some(argv) => command_builder(argv),
        // new_default_prog resolves to $SHELL (or the passwd entry) on
        // Unix and to %ComSpec%/cmd.exe on Windows, and arranges login-shell
        // argv0 semantics where applicable.
        None => CommandBuilder::new_default_prog(),
    };
    if let Some(environment) = environment {
        builder.env_clear();
        for (key, value) in environment {
            builder.env(key, value);
        }
    }
    let hooks = if use_hooks {
        let detection = match environment {
            Some(_) => hooks41::detect_shell_path(
                builder
                    .get_env("SHELL")
                    .or_else(|| builder.get_env("ComSpec")),
            ),
            None => hooks41::detect_current_shell(),
        };
        hooks41::install_shell_hooks(detection)
            .map_err(|error| io::Error::other(error.to_string()))?
    } else {
        None
    };
    if let Some(hooks) = &hooks {
        let command = hooks.command();
        let argv = builder.get_argv_mut();
        argv.push(command.program.clone());
        argv.extend(command.args.iter().cloned());
        for (key, value) in &command.env {
            builder.env(key, value);
        }
    }
    Ok((builder, hooks))
}

fn command_builder(argv: Vec<String>) -> CommandBuilder {
    let mut iter = argv.into_iter();
    let program = iter.next().expect("argv non-empty");
    let mut builder = CommandBuilder::new(program);
    builder.args(iter);
    builder
}

impl Drop for Pty {
    fn drop(&mut self) {
        let e = self.child_killer.kill();
        if e.is_err() {
            error!("Failed to kill child process: {:?}", e);
        }
    }
}

impl PtyWriter {
    /// Write bytes to the PTY (sends input to the shell).
    pub fn write(
        &mut self,
        data: &[u8],
    ) -> io::Result<()> {
        self.writer.write_all(data)
    }
}

fn pump_reader(
    start_time: std::time::Instant,
    mut reader: Box<dyn Read + Send>,
    mut tx: cueue::Writer<u8>,
    consumer_thread: Arc<OnceLock<Thread>>,
    pending_read: Arc<AtomicBool>,
    stop_pump: Arc<AtomicBool>,
) {
    let mut buf = [0u8; MAX_READ_CHUNK];
    let mut read = false;

    while !stop_pump.load(Ordering::Acquire) {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut remaining = &buf[..n];
        while !remaining.is_empty() {
            if stop_pump.load(Ordering::Acquire) {
                return;
            }

            let chunk = tx.write_chunk();
            let written = chunk.len().min(remaining.len());
            if written == 0 {
                // Reading or dropping the consumer wakes us. An unpark
                // before park leaves a token, so neither wake can be lost.
                thread::park();
                continue;
            }
            chunk[..written].copy_from_slice(&remaining[..written]);
            tx.commit(written);
            remaining = &remaining[written..];

            if !pending_read.swap(true, Ordering::AcqRel)
                && let Some(t) = consumer_thread.get()
            {
                if !read {
                    info!("TTFR: {} ms", start_time.elapsed().as_millis());
                    read = true;
                }
                t.unpark();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::time::Duration;
    use std::time::Instant;

    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn default_shell_without_hooks_uses_portable_default_program() {
        let (builder, hooks) = shell_command(None, false, None).unwrap();

        assert!(builder.is_default_prog());
        assert!(hooks.is_none());
    }

    #[test]
    fn explicit_command_ignores_shell_hooks_flag() {
        let (builder, hooks) = shell_command(
            Some(vec!["echo".to_owned(), "hello".to_owned()]),
            true,
            None,
        )
        .unwrap();

        assert_eq!(
            builder.get_argv(),
            &[OsStr::new("echo"), OsStr::new("hello")]
        );
        assert!(hooks.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_wakes_renderer() {
        let (exit_tx, exit_rx) = mpsc::channel();
        let (observed_tx, observed_rx) = mpsc::channel();
        let renderer = thread::spawn(move || {
            loop {
                thread::park_timeout(TEST_TIMEOUT * 2);
                match exit_rx.try_recv() {
                    Ok(tab_id) => {
                        observed_tx.send(tab_id).unwrap();
                        return;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }
        });
        let (_pty, _writer, _reader) = Pty::spawn(
            42u64,
            80,
            24,
            8,
            16,
            None,
            Some(["/bin/sh", "-c", "exit 0"].map(String::from).into()),
            None,
            false,
            None,
            Arc::new(OnceLock::new()),
            Arc::new(OnceLock::from(renderer.thread().clone())),
            exit_tx,
        )
        .unwrap();

        assert_eq!(observed_rx.recv_timeout(TEST_TIMEOUT).unwrap(), 42);
        renderer.join().unwrap();
    }

    #[test]
    fn full_pump_resumes_on_read_and_stops_on_drop() {
        struct ObservedReads(mpsc::Sender<()>);

        impl Read for ObservedReads {
            fn read(
                &mut self,
                buf: &mut [u8],
            ) -> io::Result<usize> {
                buf.fill(b'x');
                self.0.send(()).unwrap();
                Ok(buf.len())
            }
        }

        let (read_tx, rx) = cueue(MAX_BUFFER).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let pump = thread::spawn(move || {
            pump_reader(
                Instant::now(),
                Box::new(ObservedReads(started_tx)),
                read_tx,
                Arc::new(OnceLock::new()),
                pump_pending_read,
                pump_stop,
            );
            done_tx.send(()).unwrap();
        });
        let mut reader = PtyReader {
            rx,
            pump_thread: pump.thread().clone(),
            stop_pump,
            pending_read,
        };

        // The read after the queue fills has one more chunk to write.
        for _ in 0..=MAX_BUFFER / MAX_READ_CHUNK {
            started_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        }
        let mut buf = [0; MAX_READ_CHUNK];
        assert_eq!(reader.read(&mut buf), buf.len());
        assert!(buf.iter().all(|&byte| byte == b'x'));

        // The pump can read again only after writing the queued chunk.
        // The queue is full again when we drop the consumer.
        started_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        drop(reader);
        done_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        pump.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_size_reports_text_area_pixels_on_spawn_and_resize() {
        fn native_size(pty: &Pty) -> (u16, u16, u16, u16) {
            let size = pty.master.get_size().unwrap();
            (size.cols, size.rows, size.pixel_width, size.pixel_height)
        }

        let (exit_tx, _exit_rx) = mpsc::channel();
        let (pty, _writer, _reader) = Pty::spawn(
            0u64,
            80,
            24,
            8,
            16,
            None,
            Some(["/bin/sh", "-c", "read -r line"].map(String::from).into()),
            None,
            false,
            None,
            Arc::new(OnceLock::new()),
            Arc::new(OnceLock::new()),
            exit_tx,
        )
        .unwrap();

        assert_eq!(native_size(&pty), (80, 24, 640, 384));
        pty.resize(100, 30, 8, 16);
        assert_eq!(native_size(&pty), (100, 30, 800, 480));
        pty.resize(100, 30, 9, 18);
        assert_eq!(native_size(&pty), (100, 30, 900, 540));
        pty.resize(100, 30, u32::MAX, 18);
        assert_eq!(native_size(&pty), (100, 30, u16::MAX, 540));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_group_parser_skips_ppid_field() {
        let stat = "1234 (selftest41) S 4321 5678 5678 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0";
        let after_comm = stat.rsplit_once(") ").unwrap().1;
        let mut fields = after_comm.split_ascii_whitespace();
        let _state = fields.next().unwrap();
        let _ppid = fields.next().unwrap();
        let pgrp: libc::pid_t = fields.next().unwrap().parse().unwrap();
        assert_eq!(pgrp, 5678);
    }
}

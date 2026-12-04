#![allow(clippy::too_many_arguments)]

//! PTY process plumbing for `term41`.
//!
//! Spawns a child process under `portable-pty`, splits the master side into
//! read/write/control handles, and pumps output into a bounded ring buffer so
//! huge bursts of PTY output cannot grow memory without limit.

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
use portable_pty::Child;
use portable_pty::ChildKiller;
use portable_pty::CommandBuilder;
pub use portable_pty::ExitStatus;
use portable_pty::MasterPty;
use portable_pty::PtyPair;
use portable_pty::PtySize;
use portable_pty::native_pty_system;

#[macro_use]
extern crate log;

mod environment;
#[cfg(target_os = "linux")]
mod polling;

pub use environment::ChildEnvironment;
#[cfg(target_os = "linux")]
pub use polling::PollingPty;

/// Maximum number of bytes read from the PTY in one pump iteration.
pub const MAX_READ_CHUNK: usize = 64 * 1024;
// Keep PTY read-ahead modest so interactive control input (Ctrl+C, etc.)
// doesn't end up visually stuck behind tens of megabytes of already-buffered
// output during huge bursts like `cat bigfile`.
/// Maximum bytes buffered between the PTY pump thread and terminal thread.
pub const MAX_BUFFER: usize = MAX_READ_CHUNK * 2; // 128 KB

/// Result of a non-blocking read from the PTY output queue.
#[derive(Debug)]
pub enum PtyRead<'a> {
    Data(usize),
    Pending,
    Eof,
    Failed(&'a io::Error),
}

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
    read_end: Arc<OnceLock<io::Result<()>>>,
}

impl PtyReader {
    /// Release the coalesce flag so the reader thread is free to unpark us
    /// again. Call at the top of a drain — if the reader races us during the
    /// drain, we see its data in the ring this pass, and its wakeup
    /// re-enters us cleanly next pass.
    pub fn clear_pending(&self) {
        self.pending_read.store(false, Ordering::Release);
    }

    /// Read queued bytes without blocking. EOF and errors are reported only
    /// after all queued bytes have been consumed. An empty buffer returns
    /// `Pending` without consuming anything.
    pub fn read(
        &mut self,
        buf: &mut [u8],
    ) -> PtyRead<'_> {
        if buf.is_empty() {
            return PtyRead::Pending;
        }
        // Observe completion before checking the queue. If the pump finished,
        // all its writes are visible to this read.
        let read_end = self.read_end.get();
        let data = self
            .rx
            .limited_read_chunk(buf.len().min(MAX_READ_CHUNK) as u64);
        let read_len = data.len();
        buf[..read_len].copy_from_slice(data);
        self.rx.commit();
        if read_len != 0 {
            self.pump_thread.unpark();
            return PtyRead::Data(read_len);
        }

        match read_end {
            None => PtyRead::Pending,
            Some(Ok(())) => PtyRead::Eof,
            Some(Err(error)) => PtyRead::Failed(error),
        }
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
    child_status: Arc<OnceLock<io::Result<ExitStatus>>>,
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
    /// On Unix, `environment` replaces inherited variables before term41 adds
    /// its terminal settings and selected shell hooks.
    ///
    /// `data_thread` is the thread that consumes PTY output (the terminal
    /// thread). The PTY pump thread unparks it when new data arrives.
    ///
    /// `on_child_exit` runs on the watcher thread after the child wait
    /// result is available through [`Self::child_status`].
    pub fn spawn(
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<String>>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        environment: Option<ChildEnvironment>,
        data_thread: Arc<OnceLock<Thread>>,
        on_child_exit: impl FnOnce() + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)> {
        let start_time = std::time::Instant::now();
        let prepared = prepare_pty(
            pty_size(cols, rows, cell_width, cell_height),
            term_features,
            command,
            shell_hooks,
            cwd,
            environment,
        )?;

        // Set up the pump and watcher before launching the child so a failure
        // to allocate a queue or start a thread cannot leave it running.
        let reader = prepared
            .pair
            .master
            .try_clone_reader()
            .map_err(io::Error::other)?;
        let writer = prepared
            .pair
            .master
            .take_writer()
            .map_err(io::Error::other)?;
        let (read_tx, rx) = cueue(MAX_BUFFER)?;
        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let read_end = Arc::new(OnceLock::new());
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let pump_read_end = read_end.clone();

        // The pump thread unparks the data consumer (terminal thread) when
        // new bytes arrive.
        let pump = thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                pump_reader(
                    start_time,
                    reader,
                    read_tx,
                    &data_thread,
                    pump_pending_read,
                    pump_stop,
                    &pump_read_end,
                );
            })
            .map_err(io::Error::other)?;
        let pty_reader = PtyReader {
            rx,
            pump_thread: pump.thread().clone(),
            stop_pump,
            pending_read,
            read_end,
        };

        let child_status = Arc::new(OnceLock::new());
        let watcher_status = child_status.clone();
        let (child_tx, child_rx) = mpsc::channel::<Box<dyn Child + Send + Sync>>();
        thread::Builder::new()
            .name("child-watcher".into())
            .spawn(move || {
                if let Ok(mut child) = child_rx.recv() {
                    let _ = watcher_status.set(child.wait());
                    on_child_exit();
                }
            })
            .map_err(io::Error::other)?;

        let StartedPty {
            master,
            child,
            hooks,
        } = prepared.start()?;
        let child_killer = child.clone_killer();
        if let Err(mpsc::SendError(mut child)) = child_tx.send(child) {
            if child.kill().is_ok() {
                let _ = child.wait();
            } else {
                let _ = child.try_wait();
            }
            return Err(io::Error::other("Child status watcher stopped"));
        }

        Ok((
            Self {
                master,
                child_killer,
                child_status,
                _hooks: hooks,
            },
            PtyWriter { writer },
            pty_reader,
        ))
    }

    /// Return the child wait result if available, independently of PTY EOF.
    pub fn child_status(&self) -> Option<&io::Result<ExitStatus>> {
        self.child_status.get()
    }

    /// Notify the PTY of a terminal resize and return the native result.
    pub fn resize(
        &self,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> io::Result<()> {
        self.master
            .resize(pty_size(cols, rows, cell_width, cell_height))
            .map_err(io::Error::other)
    }
}

struct PreparedPty {
    pair: PtyPair,
    command: CommandBuilder,
    hooks: Option<hooks41::InstalledHooks>,
    scoped_environment: bool,
}

struct StartedPty {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    hooks: Option<hooks41::InstalledHooks>,
}

impl PreparedPty {
    fn start(self) -> io::Result<StartedPty> {
        let child = self
            .pair
            .slave
            .spawn_command(self.command)
            .map_err(|error| {
                if self.scoped_environment {
                    // Path lookup errors can contain caller environment values.
                    io::Error::other("Failed to spawn the requested child program")
                } else {
                    io::Error::other(error)
                }
            })?;
        // Drop our copy of the slave so child exit can signal EOF.
        drop(self.pair.slave);
        #[cfg(unix)]
        debug!(
            "Spawned child with PID {:?}, PTY master fd {:?}.",
            child.process_id(),
            self.pair.master.as_raw_fd(),
        );
        #[cfg(not(unix))]
        debug!("Spawned child with PID {:?}.", child.process_id());
        Ok(StartedPty {
            master: self.pair.master,
            child,
            hooks: self.hooks,
        })
    }
}

fn prepare_pty(
    size: PtySize,
    term_features: Option<String>,
    command: Option<Vec<String>>,
    shell_hooks: bool,
    cwd: Option<std::path::PathBuf>,
    environment: Option<ChildEnvironment>,
) -> io::Result<PreparedPty> {
    #[cfg(not(unix))]
    if environment.is_some() {
        // ConPTY can log caller-derived program paths on launch failure.
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Caller-supplied environments are currently supported only on Unix",
        ));
    }
    let (mut command, hooks) = shell_command(command, shell_hooks, environment.as_ref())?;
    command.env("TERM", "xterm-256color");
    // Advertise the iTerm2 features used by inline-image applications.
    command.env("TERM_PROGRAM", "iTerm.app");
    command.env("TERM_PROGRAM_VERSION", "3.5.0");
    let scoped_environment = environment.is_some();
    match term_features {
        Some(features) => command.env("TERM_FEATURES", features),
        None if scoped_environment => command.env_remove("TERM_FEATURES"),
        None => {}
    }
    match cwd {
        Some(dir) => {
            if scoped_environment && (!dir.is_absolute() || !dir.metadata()?.is_dir()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Child working directory must be an absolute directory",
                ));
            }
            command.cwd(dir);
        }
        None => {
            if let Ok(dir) = std::env::current_dir() {
                command.cwd(dir);
            }
        }
    }
    let pair = native_pty_system()
        .openpty(size)
        .map_err(io::Error::other)?;
    Ok(PreparedPty {
        pair,
        command,
        hooks,
        scoped_environment,
    })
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
    environment: Option<&ChildEnvironment>,
) -> io::Result<(CommandBuilder, Option<hooks41::InstalledHooks>)> {
    #[cfg(unix)]
    if let Some(environment) = environment {
        environment::validate_shell(environment)?;
    }
    let (mut builder, hooks) = match command {
        Some(argv) if !argv.is_empty() => (command_builder(argv), None),
        _ if shell_hooks => hooked_default_shell_command(environment)?,
        // Leave default-shell lookup and login argv0 to portable-pty.
        _ => (CommandBuilder::new_default_prog(), None),
    };
    if let Some(environment) = environment {
        environment.apply(&mut builder);
    }
    if let Some(hooks) = &hooks {
        for (key, value) in &hooks.command().env {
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

fn hooked_default_shell_command(
    environment: Option<&ChildEnvironment>
) -> io::Result<(CommandBuilder, Option<hooks41::InstalledHooks>)> {
    let installation = match environment {
        Some(environment) => {
            let detection = hooks41::detect_shell_path(environment.shell());
            if !matches!(detection, hooks41::ShellDetection::Supported { .. }) {
                return Ok((CommandBuilder::new_default_prog(), None));
            }
            hooks41::install_shell_hooks(detection)
        }
        None => hooks41::install_current_shell_hooks(),
    };
    let Some(hooks) = installation.map_err(io::Error::other)? else {
        return Ok((CommandBuilder::new_default_prog(), None));
    };

    let mut builder = CommandBuilder::new(&hooks.command().program);
    builder.args(&hooks.command().args);
    Ok((builder, Some(hooks)))
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Once wait has reaped the child, its PID may be reused.
        if self.child_status().is_some_and(Result::is_ok) {
            return;
        }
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
    consumer_thread: &OnceLock<Thread>,
    pending_read: Arc<AtomicBool>,
    stop_pump: Arc<AtomicBool>,
    read_end: &OnceLock<io::Result<()>>,
) {
    let mut buf = [0u8; MAX_READ_CHUNK];
    let mut read = false;

    let result = loop {
        if stop_pump.load(Ordering::Acquire) {
            return;
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(error),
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
    };

    // Wake even if the last read queued no bytes and the consumer is parked.
    let _ = read_end.set(result);
    if let Some(thread) = consumer_thread.get() {
        thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::mpsc;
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

    #[cfg(target_os = "linux")]
    #[test]
    fn hooks_use_the_callers_shell_and_override_its_hook_variables() {
        let directory = tempfile::tempdir().unwrap();
        let shell = directory.path().join("zsh");
        std::os::unix::fs::symlink("/bin/sh", &shell).unwrap();
        let environment = ChildEnvironment::new([
            ("SHELL".into(), shell.clone().into_os_string()),
            ("ZDOTDIR".into(), "caller-zdotdir".into()),
        ])
        .unwrap();

        let (builder, hooks) = shell_command(None, true, Some(&environment)).unwrap();
        let hooks = hooks.unwrap();
        assert_eq!(builder.get_argv()[0], shell);
        assert_eq!(builder.get_env("SHELL"), Some(shell.as_os_str()));
        assert_eq!(
            builder.get_env("ZDOTDIR"),
            Some(hooks.command().env[0].1.as_os_str())
        );
        assert_ne!(
            builder.get_env("ZDOTDIR"),
            Some(OsStr::new("caller-zdotdir"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn invalid_caller_shell_is_rejected_without_exposing_its_value() {
        let shell = "caller-private-relative-shell";
        let environment = ChildEnvironment::new([("SHELL".into(), shell.into())]).unwrap();
        let error = shell_command(None, false, Some(&environment))
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!error.to_string().contains(shell));
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_notifies_host_and_leaves_output_readable() {
        let (exit_tx, exit_rx) = mpsc::channel();
        let (pty, _writer, mut reader) = Pty::spawn(
            80,
            24,
            8,
            16,
            None,
            Some(
                ["/bin/sh", "-c", "printf final-output; exit 23"]
                    .map(String::from)
                    .into(),
            ),
            false,
            None,
            None,
            Arc::new(OnceLock::from(thread::current())),
            move || {
                exit_tx.send(()).unwrap();
            },
        )
        .unwrap();

        exit_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        let status = pty.child_status().unwrap().as_ref().unwrap();
        assert_eq!(status.exit_code(), 23);
        assert!(status.signal().is_none());

        assert_eq!(read_to_eof(&mut reader), b"final-output");
    }

    #[cfg(unix)]
    fn read_to_eof(reader: &mut PtyReader) -> Vec<u8> {
        let deadline = Instant::now() + TEST_TIMEOUT;
        let mut output = Vec::new();
        // Force more than one read even if the pump queued all output at once.
        let mut buf = [0; 5];
        loop {
            reader.clear_pending();
            match reader.read(&mut buf) {
                PtyRead::Data(n) => output.extend_from_slice(&buf[..n]),
                PtyRead::Pending => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "PTY output did not reach EOF");
                    thread::park_timeout(remaining);
                }
                PtyRead::Eof => break,
                PtyRead::Failed(error) => panic!("PTY read failed: {error}"),
            }
        }
        output
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_gets_the_callers_environment_and_term41_overrides() {
        check_child_environment(Some("term41-features"), "term41-features");
        check_child_environment(None, "unset");
    }

    #[cfg(target_os = "linux")]
    fn check_child_environment(
        term_features: Option<&str>,
        expected_features: &str,
    ) {
        let original_term = std::env::var_os("TERM");
        let env = ChildEnvironment::new(
            [
                ("TERM", "caller-term"),
                ("TERM_PROGRAM", "caller-term-program"),
                ("TERM_FEATURES", "caller-term-features"),
                ("TERM41_TEST_ENV", "from-caller"),
                ("SHELL", "/bin/sh"),
            ]
            .map(|(name, value)| (name.into(), value.into())),
        )
        .unwrap();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (pty, _writer, mut reader) = Pty::spawn(
            80,
            24,
            8,
            16,
            term_features.map(String::from),
            Some(
                [
                    "/bin/sh",
                    "-c",
                    r#"printf '%s\n' "$TERM41_TEST_ENV" "$PWD" "$TERM" "$TERM_PROGRAM" "${TERM_FEATURES-unset}" "${CARGO_MANIFEST_DIR-unset}""#,
                ]
                .map(String::from)
                .into(),
            ),
            false,
            Some("/".into()),
            Some(env),
            Arc::new(OnceLock::from(thread::current())),
            move || {
                exit_tx.send(()).unwrap();
            },
        )
        .unwrap();

        let expected = [
            "from-caller",
            "/",
            "xterm-256color",
            "iTerm.app",
            expected_features,
            "unset",
            "",
        ]
        .join("\r\n");
        assert_eq!(read_to_eof(&mut reader), expected.as_bytes());
        exit_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(pty.child_status().unwrap().as_ref().unwrap().success());
        assert_eq!(std::env::var_os("TERM"), original_term);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_launch_uses_the_callers_shell() {
        let environment = ChildEnvironment::new([("SHELL".into(), "/bin/false".into())]).unwrap();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (pty, _writer, _reader) = Pty::spawn(
            80,
            24,
            8,
            16,
            None,
            None,
            false,
            Some("/".into()),
            Some(environment),
            Arc::new(OnceLock::from(thread::current())),
            move || {
                exit_tx.send(()).unwrap();
            },
        )
        .unwrap();

        exit_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        assert_eq!(pty.child_status().unwrap().as_ref().unwrap().exit_code(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_launch_does_not_report_an_exit_or_expose_the_callers_path() {
        let environment =
            ChildEnvironment::new([("PATH".into(), "/term41-private-test-path".into())]).unwrap();
        let (exit_tx, exit_rx) = mpsc::channel();
        let result = Pty::spawn(
            80,
            24,
            8,
            16,
            None,
            Some(vec!["missing-program".into()]),
            false,
            Some("/".into()),
            Some(environment),
            Arc::new(OnceLock::new()),
            move || {
                let _ = exit_tx.send(());
            },
        );
        let error = result.err().unwrap();
        assert!(!error.to_string().contains("term41-private-test-path"));
        assert_eq!(
            exit_rx.recv_timeout(TEST_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_launch_rejects_relative_or_missing_working_directories() {
        let directory = tempfile::tempdir().unwrap();
        for (cwd, kind) in [
            ("relative".into(), io::ErrorKind::InvalidInput),
            (directory.path().join("missing"), io::ErrorKind::NotFound),
        ] {
            let result = Pty::spawn(
                80,
                24,
                8,
                16,
                None,
                Some(vec!["/bin/sh".into()]),
                false,
                Some(cwd),
                Some(ChildEnvironment::new([]).unwrap()),
                Arc::new(OnceLock::new()),
                || {},
            );
            assert_eq!(result.err().unwrap().kind(), kind);
        }
    }

    #[test]
    fn read_failure_is_reported_after_queued_output() {
        let (tx, rx) = cueue(MAX_BUFFER).unwrap();
        let read_end = Arc::new(OnceLock::new());
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pending_read = Arc::new(AtomicBool::new(false));
        let mut reader = PtyReader {
            rx,
            pump_thread: thread::current(),
            read_end: read_end.clone(),
            stop_pump: stop_pump.clone(),
            pending_read: pending_read.clone(),
        };
        let mut buf = [0; 8];
        assert!(matches!(reader.read(&mut buf), PtyRead::Pending));

        struct FailingRead(bool);
        impl Read for FailingRead {
            fn read(
                &mut self,
                buf: &mut [u8],
            ) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "read failed"));
                }
                self.0 = true;
                buf[..4].copy_from_slice(b"tail");
                Ok(4)
            }
        }

        pump_reader(
            Instant::now(),
            Box::new(FailingRead(false)),
            tx,
            &OnceLock::new(),
            pending_read,
            stop_pump,
            &read_end,
        );
        assert!(matches!(reader.read(&mut buf), PtyRead::Data(4)));
        assert_eq!(&buf[..4], b"tail");
        assert!(matches!(
            reader.read(&mut buf),
            PtyRead::Failed(error) if error.kind() == io::ErrorKind::BrokenPipe
        ));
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
        let read_end = Arc::new(OnceLock::new());
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let pump_read_end = read_end.clone();
        let pump = thread::spawn(move || {
            pump_reader(
                Instant::now(),
                Box::new(ObservedReads(started_tx)),
                read_tx,
                &OnceLock::new(),
                pump_pending_read,
                pump_stop,
                &pump_read_end,
            );
            done_tx.send(()).unwrap();
        });
        let mut reader = PtyReader {
            rx,
            pump_thread: pump.thread().clone(),
            stop_pump,
            pending_read,
            read_end,
        };

        // The read after the queue fills has one more chunk to write.
        for _ in 0..=MAX_BUFFER / MAX_READ_CHUNK {
            started_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        }
        let mut buf = [0; MAX_READ_CHUNK];
        assert!(matches!(reader.read(&mut buf), PtyRead::Data(n) if n == buf.len()));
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

        let (pty, _writer, _reader) = Pty::spawn(
            80,
            24,
            8,
            16,
            None,
            Some(["/bin/sh", "-c", "read -r line"].map(String::from).into()),
            false,
            None,
            None,
            Arc::new(OnceLock::new()),
            || {},
        )
        .unwrap();

        assert_eq!(native_size(&pty), (80, 24, 640, 384));
        pty.resize(100, 30, 8, 16).unwrap();
        assert_eq!(native_size(&pty), (100, 30, 800, 480));
        pty.resize(100, 30, 9, 18).unwrap();
        assert_eq!(native_size(&pty), (100, 30, 900, 540));
        pty.resize(100, 30, u32::MAX, 18).unwrap();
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

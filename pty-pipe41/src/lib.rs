#![allow(clippy::too_many_arguments)]

//! PTY process plumbing for `term41`.
//!
//! Spawns a child process in a PTY, splits the master side into
//! read/write/control handles, and pumps output into a bounded ring buffer so
//! huge bursts of PTY output cannot grow memory without limit.

use std::ffi::OsString;
use std::io;
use std::io::Read;
#[cfg(test)]
use std::io::Write;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
use std::thread;
#[cfg(test)]
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

#[macro_use]
extern crate log;

mod paste;
mod runtime;
pub use runtime::ConsumerWake;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
mod writer;

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::process::Child as PlatformChild;

pub use paste::EditKeyRun;
#[cfg(unix)]
use unix::shell_command;
#[cfg(windows)]
use windows::Command as WindowsCommand;
#[cfg(windows)]
use windows::Console as PlatformMaster;
#[cfg(windows)]
use windows::Process as PlatformChild;
#[cfg(windows)]
use windows::PtySize;
#[cfg(windows)]
use windows::pty_size;
pub use writer::InputDelivery;
pub use writer::PtyWriter;
pub use writer::WriteReservation;

#[cfg(unix)]
type PlatformMaster = pty_process::blocking::Pty;

/// The PTY text area in cells and the dimensions of each cell in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtyGeometry {
    pub cols: u32,
    pub rows: u32,
    pub cell_width: u32,
    pub cell_height: u32,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PtySize {
    rows: u16,
    cols: u16,
    pixel_width: u16,
    pixel_height: u16,
}

#[derive(Debug, Clone)]
pub struct ExitStatus {
    code: u32,
    signal: Option<String>,
}

impl ExitStatus {
    pub fn with_exit_code(code: u32) -> Self {
        Self { code, signal: None }
    }

    pub fn with_signal(signal: &str) -> Self {
        Self {
            code: 1,
            signal: Some(signal.to_owned()),
        }
    }

    pub fn success(&self) -> bool {
        self.code == 0 && self.signal.is_none()
    }

    pub fn exit_code(&self) -> u32 {
        self.code
    }

    pub fn signal(&self) -> Option<&str> {
        self.signal.as_deref()
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        if self.success() {
            f.write_str("Success")
        } else if let Some(signal) = &self.signal {
            write!(f, "Terminated by {signal}")
        } else {
            write!(f, "Exited with code {}", self.code)
        }
    }
}

/// Maximum number of bytes read from the PTY in one pump iteration.
pub const MAX_READ_CHUNK: usize = 64 * 1024;
// Keep PTY read-ahead modest so interactive control input (Ctrl+C, etc.)
// doesn't end up visually stuck behind tens of megabytes of already-buffered
// output during huge bursts like `cat bigfile`.
/// Maximum bytes in the ring between the PTY reader and terminal task.
pub const MAX_BUFFER: usize = MAX_READ_CHUNK * 2; // 128 KB
#[cfg(any(test, windows))]
const IO_RETRY_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(test)]
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg_attr(windows, derive(Clone))]
pub enum LaunchCommand {
    Argv(Vec<OsString>),
    #[cfg(windows)]
    Cmd(OsString),
}

/// Child process settings. By default, launch the user's shell without hooks
/// and inherit the parent's environment and working directory.
#[derive(Default)]
pub struct PtyLaunchOptions<'a> {
    /// The command to run instead of the user's default shell.
    pub command: Option<LaunchCommand>,
    /// Replace the inherited environment before applying terminal and hook
    /// settings.
    pub environment: Option<&'a [(OsString, OsString)]>,
    pub cwd: Option<std::path::PathBuf>,
    pub shell_hooks: bool,
    pub term_features: Option<String>,
    /// On Unix, set the child's file creation mask without changing the
    /// parent's.
    pub umask: Option<u16>,
}

static LIVE_CHILD_WATCHERS: AtomicUsize = AtomicUsize::new(0);

/// Whether a PTY child watcher still owns process cleanup.
pub fn child_cleanup_pending() -> bool {
    LIVE_CHILD_WATCHERS.load(Ordering::Acquire) != 0
}

struct ChildWatcherLifetime;

impl ChildWatcherLifetime {
    fn new() -> Self {
        LIVE_CHILD_WATCHERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ChildWatcherLifetime {
    fn drop(&mut self) {
        LIVE_CHILD_WATCHERS.fetch_sub(1, Ordering::AcqRel);
    }
}
const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const EXIT_DRAIN_LIMIT: Duration = Duration::from_secs(30);
const LEGACY_CLOSE_GRACE: Duration = Duration::from_secs(2);
const STAGED_OUTPUT_WAIT: Duration = Duration::from_millis(250);

fn hard_exit_drain_deadline(
    exited: Instant,
    consumer_started: Instant,
) -> Instant {
    // Startup may have filled the output ring before the consumer started.
    // Allow it a full window to read that output.
    exited.max(consumer_started) + EXIT_DRAIN_LIMIT
}

/// Read half of a PTY connection. The terminal task drains this bounded
/// ring without involving the render thread.
pub struct PtyReader {
    pump_wake: ConsumerWake,
    #[cfg(all(test, windows))]
    pump: Option<(thread::JoinHandle<()>, bool)>,
    stop_pump: Arc<AtomicBool>,
    /// The reader only wakes the consumer on the false->true transition, so
    /// a burst of reads produces a single wakeup instead of one per read.
    /// The consumer clears it at the top of its drain.
    pending_read: Arc<AtomicBool>,
    output: Arc<parking_lot::Mutex<OutputBuffer>>,
    child_exited_at: Arc<OnceLock<Instant>>,
    exit_drain: ExitDrain,
    disable_input: Option<ReaderSignal>,
    close_legacy_console: Option<ReaderSignal>,
    cancel_native_read: Option<ReaderSignal>,
}

type ReaderSignal = Box<dyn FnOnce() + Send + Sync>;

#[derive(Default)]
enum ExitDrain {
    #[default]
    Reading,
    Closing(Instant),
    Cutoff,
}

enum ExitDrainAction {
    CloseLegacyConsole { hard_limit: Instant },
    Cutoff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtyOutputEnd {
    Eof,
    DrainTimeout,
    ReadFailed,
}

#[derive(Default)]
enum PumpOutput {
    #[default]
    Reading,
    Staged(usize),
    DrainingStaged(usize),
    Ended(PtyOutputEnd),
}

struct OutputBuffer {
    bytes: std::collections::VecDeque<u8>,
    state: PumpOutput,
    consumer_started: Option<Instant>,
}

impl Default for OutputBuffer {
    fn default() -> Self {
        Self {
            bytes: std::collections::VecDeque::with_capacity(MAX_BUFFER),
            state: PumpOutput::Reading,
            consumer_started: None,
        }
    }
}

impl PtyReader {
    /// Start enforcing the hard exit drain deadline in the pump once the
    /// consumer is ready to drain its output.
    pub fn begin_exit_drain_window(
        &self,
        started: Instant,
    ) {
        self.output.lock().consumer_started.get_or_insert(started);
    }

    /// True once the pump has committed its last bytes. Check before the
    /// final ring read so an empty read cannot race the pump's last commit.
    pub fn output_ended(&self) -> bool {
        self.output_end().is_some()
    }

    pub fn output_end(&self) -> Option<PtyOutputEnd> {
        match self.output.lock().state {
            PumpOutput::Ended(end) => Some(end),
            _ => None,
        }
    }

    /// Deadline for the next drain action if the consumer is waiting for
    /// output.
    pub fn next_exit_drain_deadline(
        &self,
        consumer_started: Instant,
        last_output_or_start: Instant,
    ) -> Option<Instant> {
        self.exit_drain_step(consumer_started, last_output_or_start, true)
            .map(|(deadline, _)| deadline)
    }

    fn exit_drain_step(
        &self,
        consumer_started: Instant,
        last_output_or_start: Instant,
        idle: bool,
    ) -> Option<(Instant, ExitDrainAction)> {
        match self.exit_drain {
            ExitDrain::Reading => {
                let exited = *self.child_exited_at.get()?;
                let hard_limit = hard_exit_drain_deadline(exited, consumer_started);
                let idle_limit = exited.max(last_output_or_start) + EXIT_DRAIN_TIMEOUT;
                if idle && idle_limit < hard_limit {
                    let action = if self.close_legacy_console.is_some() {
                        ExitDrainAction::CloseLegacyConsole { hard_limit }
                    } else {
                        ExitDrainAction::Cutoff
                    };
                    Some((idle_limit, action))
                } else {
                    Some((hard_limit, ExitDrainAction::Cutoff))
                }
            }
            ExitDrain::Closing(deadline) => Some((deadline, ExitDrainAction::Cutoff)),
            ExitDrain::Cutoff => None,
        }
    }

    /// Advance the exit drain. Returns true when new reads were cut off.
    /// A legacy console is asked to close at idle while reads remain active
    /// so the pump can capture output written by `ClosePseudoConsole`.
    pub fn advance_exit_drain(
        &mut self,
        consumer_started: Instant,
        last_output_or_start: Instant,
        idle: bool,
        now: Instant,
    ) -> bool {
        let Some((deadline, action)) =
            self.exit_drain_step(consumer_started, last_output_or_start, idle)
        else {
            return false;
        };
        if now < deadline {
            return false;
        }
        if let ExitDrainAction::CloseLegacyConsole { hard_limit } = action
            && now < hard_limit
        {
            self.request_legacy_close();
            self.exit_drain = ExitDrain::Closing((now + LEGACY_CLOSE_GRACE).min(hard_limit));
            return false;
        }
        self.exit_drain = ExitDrain::Cutoff;
        self.stop_reading()
    }

    fn request_legacy_close(&mut self) {
        if let Some(close) = self.close_legacy_console.take() {
            close();
        }
    }

    fn stop_reading(&mut self) -> bool {
        let mut output = self.output.lock();
        let state = match output.state {
            PumpOutput::Reading => PumpOutput::Ended(PtyOutputEnd::DrainTimeout),
            PumpOutput::Staged(remaining) => PumpOutput::DrainingStaged(remaining),
            _ => return false,
        };
        if let Some(disable_input) = self.disable_input.take() {
            disable_input();
        }
        output.state = state;
        drop(output);
        self.pump_wake.notify();
        self.interrupt_native_read();
        true
    }

    fn interrupt_native_read(&mut self) {
        if let Some(cancel) = self.cancel_native_read.take() {
            cancel();
        }
        self.request_legacy_close();
    }

    /// Number of bytes already accepted from the PTY, including a staged read.
    /// Only this consumer removes bytes; subsequent reads return this prefix
    /// first.
    pub fn buffered_output_len(&mut self) -> usize {
        let output = self.output.lock();
        let staged = match output.state {
            PumpOutput::Staged(remaining) | PumpOutput::DrainingStaged(remaining) => remaining,
            _ => 0,
        };
        output.bytes.len() + staged
    }

    /// Stop accepting new PTY reads and consume the ring and any staged chunk.
    /// The pump gets a short deadline to finish writing its staged chunk.
    pub fn drain_buffered(
        &mut self,
        consume: impl FnMut(&[u8]),
    ) {
        runtime::io_runtime()
            .expect("PTY reactor")
            .block_on(self.drain_remaining(None, consume));
    }

    /// Drain accepted output on shutdown, yielding while the pump stages bytes.
    pub async fn drain_buffered_async(
        &mut self,
        wake: &Notify,
        consume: impl FnMut(&[u8]),
    ) {
        self.drain_remaining(Some(wake), consume).await;
    }

    async fn drain_remaining(
        &mut self,
        wake: Option<&Notify>,
        mut consume: impl FnMut(&[u8]),
    ) {
        self.stop_reading();
        let deadline = Instant::now() + STAGED_OUTPUT_WAIT;
        let mut buf = vec![0; MAX_READ_CHUNK];
        loop {
            self.clear_pending();
            let ended = self.output_ended();
            let read = self.read(&mut buf);
            if read != 0 {
                consume(&buf[..read]);
            } else if ended || Instant::now() >= deadline {
                break;
            } else if let Some(wake) = wake {
                let _ = tokio::time::timeout_at(deadline.into(), wake.notified()).await;
            } else {
                thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
    }

    /// Release the coalesce flag so the reader is free to wake us
    /// again. Call at the top of a drain - if the reader races us during the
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
        let limit = buf.len().min(MAX_READ_CHUNK);
        let buf = &mut buf[..limit];
        let mut output = self.output.lock();
        // Only a full ring can block the pump. Check before freeing space
        // under the same lock the pump uses to decide whether to park.
        let was_full = output.bytes.len() == MAX_BUFFER;
        let read_len = output.bytes.read(buf).expect("read from memory");
        drop(output);
        if was_full && read_len != 0 {
            self.pump_wake.notify();
        }
        read_len
    }
}

impl Drop for PtyReader {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(disable_input) = self.disable_input.take() {
            disable_input();
        }
        // This wakes a full-buffer wait. Also release any blocked native
        // read, even if other session handles still own the PTY.
        self.stop_pump.store(true, Ordering::Release);
        self.pump_wake.notify();
        self.interrupt_native_read();
    }
}

/// PTY resize and child lifetime control, owned by the render thread.
pub struct Pty {
    #[cfg(unix)]
    child_pid: u32,
    master: Arc<parking_lot::Mutex<PlatformMaster>>,
    sent_size: Arc<parking_lot::Mutex<PtySize>>,
    stop_child: Arc<AtomicBool>,
    child_watcher: Arc<Notify>,
    #[cfg(unix)]
    cancel_discard: Arc<Notify>,
    #[cfg(all(test, unix))]
    pump: Option<tokio::task::JoinHandle<()>>,
    _hooks: Option<hooks41::InstalledHooks>,
}

#[derive(Clone)]
pub struct PtyForeground {
    #[cfg(unix)]
    child_pid: u32,
    #[cfg(unix)]
    master: Arc<parking_lot::Mutex<PlatformMaster>>,
}

impl std::fmt::Debug for PtyForeground {
    fn fmt(
        &self,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        formatter
            .debug_struct("PtyForeground")
            .finish_non_exhaustive()
    }
}

impl PtyForeground {
    /// Whether a job other than the original PTY child owns the foreground.
    #[cfg(unix)]
    pub fn foreground_job_active(&self) -> Option<bool> {
        self.process_group().map(|group| group != self.child_pid)
    }

    /// Read the process group currently receiving input from this PTY.
    pub fn process_group(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            unix::process_group_leader(&self.master.lock())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Local working directory reported by the OS for the foreground group
    /// leader, when the platform and process permit reading it.
    pub fn working_directory(&self) -> Option<std::path::PathBuf> {
        #[cfg(target_os = "linux")]
        {
            let group = self.process_group()?;
            std::fs::read_link(format!("/proc/{group}/cwd")).ok()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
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
    /// `data_thread` wakes the output consumer when new data arrives.
    ///
    /// The watcher calls `child_exited` after the child exits.
    ///
    /// Use [`Self::spawn_with_options`] to pass the settings by name.
    pub fn spawn<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<OsString>>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        Self::spawn_with_umask(
            tab_id,
            cols,
            rows,
            cell_width,
            cell_height,
            term_features,
            command,
            environment,
            shell_hooks,
            cwd,
            None,
            data_thread,
            child_exited,
        )
    }

    /// Like [`Self::spawn`], with an optional Unix file creation mask for
    /// the child. The parent keeps its own mask.
    pub fn spawn_with_umask<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<OsString>>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        umask: Option<u16>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        Self::spawn_with_options(
            tab_id,
            PtyGeometry {
                cols,
                rows,
                cell_width,
                cell_height,
            },
            PtyLaunchOptions {
                term_features,
                command: command.map(LaunchCommand::Argv),
                environment,
                shell_hooks,
                cwd,
                umask,
            },
            data_thread,
            child_exited,
        )
    }

    /// Launch an argument vector or a Windows command line with positional
    /// settings. See [`Self::spawn_with_options`] for the named equivalent.
    pub fn spawn_command<TabId>(
        tab_id: TabId,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<LaunchCommand>,
        environment: Option<&[(OsString, OsString)]>,
        shell_hooks: bool,
        cwd: Option<std::path::PathBuf>,
        umask: Option<u16>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        Self::spawn_with_options(
            tab_id,
            PtyGeometry {
                cols,
                rows,
                cell_width,
                cell_height,
            },
            PtyLaunchOptions {
                term_features,
                command,
                environment,
                shell_hooks,
                cwd,
                umask,
            },
            data_thread,
            child_exited,
        )
    }

    /// Launch a child and return its control, write, and read handles.
    ///
    /// The PTY pump wakes `data_thread` when output arrives. The child
    /// watcher calls `child_exited` after the child exits.
    pub fn spawn_with_options<TabId>(
        tab_id: TabId,
        geometry: PtyGeometry,
        options: PtyLaunchOptions<'_>,
        data_thread: impl Into<ConsumerWake>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        let start_time = std::time::Instant::now();
        let PtyLaunchOptions {
            term_features,
            command,
            environment,
            shell_hooks,
            cwd,
            umask,
        } = options;

        if let Some(dir) = &cwd {
            let metadata = std::fs::metadata(dir).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "Working directory is unavailable: {}: {error}",
                        dir.display()
                    ),
                )
            })?;
            if !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("Not a working directory: {}", dir.display()),
                ));
            }
        }

        let size = pty_size(geometry);
        #[cfg(unix)]
        let (master, slave) = unix::open(size)?;

        let launch = shell_command(command, shell_hooks, environment, cwd.as_deref());
        #[cfg(unix)]
        let launch = launch.map_err(|error| spawn_error(cwd.as_deref(), error));
        let (mut cmd, hooks) = launch?;
        #[cfg(not(unix))]
        let _ = umask;
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // Advertise iTerm2 in TERM_PROGRAM so clients that gate inline-image
        // output on a hardcoded allowlist (viu, chafa, rich, etc.) emit the
        // iTerm2 OSC 1337 protocol - which we now implement. The app
        // would otherwise fall back to half-blocks even though we could
        // render full images.
        cmd.env("TERM_PROGRAM", "iTerm.app");
        cmd.env("TERM_PROGRAM_VERSION", "3.5.0");
        if let Some(features) = term_features {
            cmd.env("TERM_FEATURES", features);
        }
        #[cfg(unix)]
        let (reader, writer) = unix_master_io(&master)?;
        #[cfg(unix)]
        let cancel_discard = Arc::new(Notify::new());
        let runtime = runtime::io_runtime()?;
        let data_thread = data_thread.into();
        let output = Arc::new(parking_lot::Mutex::new(OutputBuffer::default()));
        #[cfg(unix)]
        let (child, pty_writer) = {
            let pty_writer = PtyWriter::spawn_unix(writer)?;
            let child = unix::spawn(cmd, slave, umask)
                .map_err(|error| spawn_error(cwd.as_deref(), error))?;
            (
                ChildGuard {
                    child,
                    reaped: false,
                },
                pty_writer,
            )
        };
        #[cfg(windows)]
        let windows::Session {
            console: master,
            output: reader,
            input: writer,
            process,
            legacy_close: legacy_console,
        } = PlatformMaster::spawn(size, cmd).map_err(|error| spawn_error(cwd.as_deref(), error))?;
        #[cfg(windows)]
        let child = ChildGuard {
            child: process,
            reaped: false,
        };
        #[cfg(windows)]
        let pty_writer = PtyWriter::spawn_serialized(writer).map_err(child_started_error)?;
        #[cfg(windows)]
        let cancel_output = reader.stop_handle();
        #[cfg(all(test, windows))]
        let console_released = legacy_console.is_none();
        #[cfg(windows)]
        let legacy_pump_console = legacy_console.clone();

        #[cfg(unix)]
        debug!(
            "Spawned child with PID {}, PTY master fd {}.",
            child.child.id(),
            master.as_raw_fd(),
        );
        #[cfg(not(unix))]
        debug!("Spawned child with PID {}.", child.child.id());

        #[cfg(unix)]
        let child_pid = child.child.id();
        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let pump_output = output.clone();
        let disable_input = pty_writer.input_shutdown();
        let disable_pump_input = disable_input.clone();
        let child_exited_at = Arc::new(OnceLock::new());
        let pump_exited_at = child_exited_at.clone();
        let watcher_exited_at = child_exited_at.clone();
        let child_consumer = data_thread.clone();

        let pump_wake = Arc::new(Notify::new());
        let space = pump_wake.clone();
        #[cfg(unix)]
        let discard = cancel_discard.clone();
        #[cfg(unix)]
        let pump = runtime.spawn(async move {
            let mut reader = reader;
            pump_output_bytes(
                start_time,
                MasterInput(&mut reader, &space),
                Some(&space),
                data_thread.clone(),
                pump_pending_read,
                pump_stop,
                &pump_output,
                &pump_exited_at,
                disable_pump_input,
            )
            .await;
            data_thread.notify();
            let cut_off = matches!(
                pump_output.lock().state,
                PumpOutput::Ended(PtyOutputEnd::DrainTimeout) | PumpOutput::DrainingStaged(_)
            );
            if cut_off {
                // Retained tabs still own the master. Let descendants write
                // until the tab closes without delivering late output.
                let mut buf = vec![0; MAX_READ_CHUNK];
                loop {
                    tokio::select! {
                        _ = discard.notified() => break,
                        result = read_master(&mut reader, &mut buf) => match result {
                            Ok(1..) => {}
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                            _ => break,
                        },
                    }
                }
            }
        });
        #[cfg(all(unix, not(test)))]
        drop(pump);
        #[cfg(windows)]
        let pump = thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut reader = reader;
                runtime.block_on(pump_output_bytes(
                    start_time,
                    BlockingInput(&mut reader),
                    Some(&space),
                    data_thread.clone(),
                    pump_pending_read,
                    pump_stop,
                    &pump_output,
                    &pump_exited_at,
                    disable_pump_input,
                ));
                data_thread.notify();
                #[cfg(windows)]
                if let Some(console) = legacy_pump_console {
                    console.close();
                } else {
                    let reached_native_end = matches!(
                        pump_output.lock().state,
                        PumpOutput::Ended(PtyOutputEnd::Eof | PtyOutputEnd::ReadFailed)
                    );
                    if !reached_native_end {
                        reader.discard();
                    }
                }
            })
            .map_err(child_started_error)?;
        let pty_reader = PtyReader {
            pump_wake: ConsumerWake::Task(pump_wake),
            #[cfg(all(test, windows))]
            pump: Some((pump, console_released)),
            stop_pump,
            pending_read,
            output,
            child_exited_at,
            exit_drain: ExitDrain::default(),
            disable_input: Some(Box::new(disable_input)),
            #[cfg(windows)]
            close_legacy_console: legacy_console
                .map(|console| Box::new(move || console.close()) as ReaderSignal),
            #[cfg(windows)]
            cancel_native_read: Some(Box::new(move || cancel_output.cancel())),
            #[cfg(unix)]
            close_legacy_console: None,
            #[cfg(unix)]
            cancel_native_read: None,
        };
        let stop_child = Arc::new(AtomicBool::new(false));
        let stop = stop_child.clone();
        let child_watcher = Arc::new(Notify::new());
        let cancel = child_watcher.clone();
        let lifetime = ChildWatcherLifetime::new();
        runtime.spawn(async move {
            let _lifetime = lifetime;
            let status = watch_child(child, &stop, &cancel).await;
            let _ = watcher_exited_at.set(Instant::now());
            child_exited(tab_id, status);
            child_consumer.notify();
        });

        Ok((
            Self {
                #[cfg(unix)]
                child_pid,
                master: Arc::new(parking_lot::Mutex::new(master)),
                sent_size: Arc::new(parking_lot::Mutex::new(size)),
                stop_child,
                child_watcher,
                #[cfg(unix)]
                cancel_discard,
                #[cfg(all(test, unix))]
                pump: Some(pump),
                _hooks: hooks,
            },
            pty_writer,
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
    ) -> io::Result<()> {
        self.resize_to(PtyGeometry {
            cols,
            rows,
            cell_width,
            cell_height,
        })
    }

    /// Notify the PTY of a change to the terminal text area or cell dimensions.
    pub fn resize_to(
        &self,
        geometry: PtyGeometry,
    ) -> io::Result<()> {
        resize_master(&self.master, &self.sent_size, pty_size(geometry))
    }

    /// Resize from the terminal worker when a VT command changes the text area.
    pub fn resize_handle(&self) -> impl Fn(u32, u32, u32, u32) -> io::Result<()> + Send + use<> {
        let resize = self.geometry_resize_handle();
        move |cols, rows, cell_width, cell_height| {
            resize(PtyGeometry {
                cols,
                rows,
                cell_width,
                cell_height,
            })
        }
    }

    /// Return a resize callback for the terminal worker.
    pub fn geometry_resize_handle(&self) -> impl Fn(PtyGeometry) -> io::Result<()> + Send + use<> {
        let master = self.master.clone();
        let sent_size = self.sent_size.clone();
        move |geometry| resize_master(&master, &sent_size, pty_size(geometry))
    }

    pub fn is_current_size(
        &self,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> bool {
        self.is_current_geometry(PtyGeometry {
            cols,
            rows,
            cell_width,
            cell_height,
        })
    }

    /// Whether the PTY was opened or last resized to this native size.
    pub fn is_current_geometry(
        &self,
        geometry: PtyGeometry,
    ) -> bool {
        *self.sent_size.lock() == pty_size(geometry)
    }

    pub fn foreground(&self) -> PtyForeground {
        PtyForeground {
            #[cfg(unix)]
            child_pid: self.child_pid,
            #[cfg(unix)]
            master: self.master.clone(),
        }
    }

    pub fn shell_prompt_token(&self) -> Option<&str> {
        self._hooks
            .as_ref()
            .and_then(hooks41::InstalledHooks::prompt_token)
    }

    pub fn hooked_shell(&self) -> Option<hooks41::Shell> {
        let hooks = self._hooks.as_ref()?;
        match hooks41::detect_shell_path(Some(&hooks.command().program)) {
            hooks41::ShellDetection::Supported { shell, .. } => Some(shell),
            _ => None,
        }
    }
}

/// A PTY setup error that occurred after the OS started the child.
#[derive(Debug)]
pub struct ChildStartedError(io::Error);

impl std::fmt::Display for ChildStartedError {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "child started, but PTY setup failed: {}", self.0)
    }
}

impl std::error::Error for ChildStartedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[cfg(windows)]
fn child_started_error(error: io::Error) -> io::Error {
    io::Error::other(ChildStartedError(error))
}

fn resize_master(
    master: &parking_lot::Mutex<PlatformMaster>,
    sent_size: &parking_lot::Mutex<PtySize>,
    size: PtySize,
) -> io::Result<()> {
    #[cfg(unix)]
    let resize = |size| unix::resize(&master.lock(), size);
    #[cfg(windows)]
    let resize = |size| master.lock().resize(size);
    send_pty_size(&mut sent_size.lock(), size, resize)
}

fn send_pty_size(
    last_sent: &mut PtySize,
    size: PtySize,
    resize: impl FnOnce(PtySize) -> io::Result<()>,
) -> io::Result<()> {
    if *last_sent != size {
        resize(size)?;
        *last_sent = size;
    }
    Ok(())
}

#[cfg(unix)]
fn pty_size(geometry: PtyGeometry) -> PtySize {
    let PtyGeometry {
        cols,
        rows,
        cell_width,
        cell_height,
    } = geometry;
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

fn spawn_error(
    cwd: Option<&std::path::Path>,
    error: io::Error,
) -> io::Error {
    match cwd {
        Some(dir) => io::Error::new(
            error.kind(),
            format!("Could not start session in {}: {error}", dir.display()),
        ),
        None => error,
    }
}

#[cfg(windows)]
fn shell_command(
    command: Option<LaunchCommand>,
    shell_hooks: bool,
    environment: Option<&[(OsString, OsString)]>,
    cwd: Option<&std::path::Path>,
) -> io::Result<(WindowsCommand, Option<hooks41::InstalledHooks>)> {
    let mode = command.unwrap_or_else(|| LaunchCommand::Argv(Vec::new()));
    let use_hooks = shell_hooks && matches!(&mode, LaunchCommand::Argv(argv) if argv.is_empty());
    let inherited_cwd = (cwd.is_none() && environment.is_none())
        .then(|| std::env::current_dir().ok())
        .flatten();
    let mut launch = WindowsCommand::new(mode, environment, cwd.or(inherited_cwd.as_deref()));
    let hooks = if use_hooks {
        let shell = launch.default_shell_path()?;
        let detection = hooks41::detect_shell_path(Some(&shell));
        let hook_environment = hooks41::HookEnvironment {
            zdotdir: launch.get_env("ZDOTDIR"),
            bash_env: launch.get_env("ENV"),
            posixly_correct: launch.get_env("POSIXLY_CORRECT"),
            shellopts: launch.get_env("SHELLOPTS"),
            bashopts: launch.get_env("BASHOPTS"),
        };
        match hooks41::install_shell_hooks_with_environment(detection, hook_environment) {
            Ok(hooks) => hooks,
            Err(error) => {
                warn!("{error}; starting the shell without hooks");
                None
            }
        }
    } else {
        None
    };
    if let Some(hooks) = &hooks {
        let command = hooks.command();
        launch.set_argv(command.program.clone(), command.args.iter().cloned());
        for (key, value) in &command.env {
            launch.env(key, value);
        }
    }
    Ok((launch, hooks))
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.stop_child.store(true, Ordering::Release);
        self.child_watcher.notify_one();
        #[cfg(unix)]
        self.cancel_discard.notify_one();
    }
}

struct ChildGuard {
    child: PlatformChild,
    reaped: bool,
}

impl ChildGuard {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.reaped = status.is_some();
        #[cfg(unix)]
        let status = status.map(ExitStatus::from);
        Ok(status)
    }

    #[cfg(unix)]
    fn signal(
        &self,
        signal: i32,
    ) {
        let Ok(pid) = libc::pid_t::try_from(self.child.id()) else {
            return;
        };
        if pid <= 1 {
            return;
        };
        // SAFETY: pty-process starts the child as a session leader. This
        // guard still owns the right to wait, so the PID cannot be reused.
        // If the original group does not exist, signal the leader directly.
        unsafe {
            if libc::kill(-pid, signal) == -1 {
                libc::kill(pid, signal);
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        #[cfg(unix)]
        {
            self.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
        #[cfg(windows)]
        self.child.rollback();
    }
}

async fn watch_child(
    mut child: ChildGuard,
    stop: &AtomicBool,
    cancel: &Notify,
) -> Option<ExitStatus> {
    #[cfg(target_os = "linux")]
    let mut exit_poll = child_exit_poll(&child);
    let poll_interval = Duration::from_millis(50);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                // An external SIGCHLD handler can already have reaped the
                // child. Do not signal after losing ownership of its PID.
                child.reaped = true;
                debug!("Could not wait for PTY child: {error}");
                return None;
            }
        }
        if stop.load(Ordering::Acquire) {
            #[cfg(unix)]
            child.signal(libc::SIGHUP);
            #[cfg(not(unix))]
            let _ = child.child.kill();
            let deadline = std::time::Instant::now() + Duration::from_millis(250);
            while std::time::Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) => tokio::time::sleep(poll_interval).await,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        child.reaped = true;
                        return None;
                    }
                }
            }
            // A forced shutdown can block in waitpid or ConPTY cleanup.
            // Keep the watcher alive until the blocking worker reaps it.
            let _ = tokio::task::spawn_blocking(move || drop(child)).await;
            return None;
        }
        #[cfg(target_os = "linux")]
        if let Some(exit) = &exit_poll {
            tokio::select! {
                _ = cancel.notified() => {},
                ready = exit.readable() => if ready.is_err() { exit_poll = None; },
            }
            continue;
        }
        let _ = tokio::time::timeout(poll_interval, cancel.notified()).await;
    }
}

#[cfg(target_os = "linux")]
fn child_exit_poll(child: &ChildGuard) -> Option<AsyncFd<std::os::fd::OwnedFd>> {
    use std::os::fd::FromRawFd;
    let pid = libc::pid_t::try_from(child.child.id()).ok()?;
    // SAFETY: pidfd_open takes a PID and flags. The unreaped child prevents
    // PID reuse before the syscall.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_u32) };
    if fd < 0 {
        // Older kernels and restricted environments use the timed wait.
        return None;
    }
    // SAFETY: A successful pidfd_open returns a new, owned descriptor.
    let exit = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as libc::c_int) };
    // SAFETY: The owned pidfd stays open and unchanged until deregistration.
    unsafe { AsyncFd::register_with_interest(exit, tokio::io::Interest::READABLE) }.ok()
}

#[cfg(unix)]
fn unix_master_io(master: &PlatformMaster) -> io::Result<(AsyncFd<std::fs::File>, std::fs::File)> {
    use std::os::fd::AsFd;

    let fd = master.as_raw_fd();
    let reader = std::fs::File::from(master.as_fd().try_clone_to_owned()?);
    let writer = reader.try_clone()?;
    // SAFETY: fd is a live descriptor and both fcntl commands take integer
    // arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is live and F_SETFL accepts the integer file status flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let _guard = runtime::io_runtime()?.enter();
    // SAFETY: The File owns the fd. The pump only reads it and never replaces
    // it.
    let reader = unsafe { AsyncFd::register_with_interest(reader, tokio::io::Interest::READABLE) }?;
    Ok((reader, writer))
}

#[cfg(unix)]
async fn read_master(
    reader: &mut AsyncFd<std::fs::File>,
    buf: &mut [u8],
) -> io::Result<usize> {
    let result = reader
        .async_io_mut(tokio::io::Interest::READABLE, |file| file.read(buf))
        .await;
    match result {
        // Unix PTYs can report closure of the last slave as EIO.
        Err(err) if err.raw_os_error() == Some(libc::EIO) => Ok(0),
        other => other,
    }
}

trait Input {
    async fn read_bytes(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize>;
}

#[cfg(unix)]
struct MasterInput<'a>(&'a mut AsyncFd<std::fs::File>, &'a Notify);

#[cfg(unix)]
impl Input for MasterInput<'_> {
    async fn read_bytes(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        tokio::select! {
            result = read_master(self.0, buf) => result,
            _ = self.1.notified() => Err(io::ErrorKind::Interrupted.into()),
        }
    }
}

#[cfg(any(test, windows))]
struct BlockingInput<R>(R);

#[cfg(any(test, windows))]
impl<R: Read> Input for BlockingInput<R> {
    async fn read_bytes(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(test)]
fn pump_reader(
    start_time: std::time::Instant,
    reader: impl Read,
    consumer_thread: Arc<OnceLock<Thread>>,
    pending_read: Arc<AtomicBool>,
    stop_pump: Arc<AtomicBool>,
    output: &parking_lot::Mutex<OutputBuffer>,
    child_exited_at: &OnceLock<Instant>,
    disable_input: impl FnOnce(),
) {
    runtime::io_runtime().unwrap().block_on(pump_output_bytes(
        start_time,
        BlockingInput(reader),
        None,
        consumer_thread.into(),
        pending_read,
        stop_pump,
        output,
        child_exited_at,
        disable_input,
    ));
}

async fn pump_output_bytes(
    start_time: Instant,
    mut reader: impl Input,
    space: Option<&Notify>,
    consumer: ConsumerWake,
    pending_read: Arc<AtomicBool>,
    stop_pump: Arc<AtomicBool>,
    output: &parking_lot::Mutex<OutputBuffer>,
    child_exited_at: &OnceLock<Instant>,
    disable_input: impl FnOnce(),
) {
    let mut buf = vec![0; MAX_READ_CHUNK];
    let mut read = false;

    while !stop_pump.load(Ordering::Acquire) && matches!(output.lock().state, PumpOutput::Reading) {
        let n = match reader.read_bytes(&mut buf).await {
            Ok(0) => {
                let mut output = output.lock();
                if matches!(output.state, PumpOutput::Reading) {
                    disable_input();
                    output.state = PumpOutput::Ended(PtyOutputEnd::Eof);
                }
                break;
            }
            Ok(n) => {
                // A shell can write before the terminal task starts.
                if !read {
                    info!("TTFR: {} ms", start_time.elapsed().as_millis());
                    read = true;
                }
                n
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(error) => {
                let mut output = output.lock();
                if matches!(output.state, PumpOutput::Reading) {
                    debug!("PTY read failed: {error}");
                    disable_input();
                    output.state = PumpOutput::Ended(PtyOutputEnd::ReadFailed);
                }
                break;
            }
        };
        let mut remaining = &buf[..n];
        loop {
            let written = {
                let mut buffer = output.lock();
                if remaining.len() == n && matches!(buffer.state, PumpOutput::Reading) {
                    // The consumer may still be parsing or waiting for the
                    // terminal lock. Check the deadline here before accepting
                    // another chunk.
                    if let Some((exited, started)) =
                        child_exited_at.get().zip(buffer.consumer_started)
                        && Instant::now() >= hard_exit_drain_deadline(*exited, started)
                    {
                        disable_input();
                        buffer.state = PumpOutput::Ended(PtyOutputEnd::DrainTimeout);
                        return;
                    }
                } else if !matches!(
                    buffer.state,
                    PumpOutput::Staged(_) | PumpOutput::DrainingStaged(_)
                ) {
                    return;
                }
                if stop_pump.load(Ordering::Acquire) {
                    return;
                }

                let written = (MAX_BUFFER - buffer.bytes.len()).min(remaining.len());
                buffer.bytes.extend(&remaining[..written]);
                remaining = &remaining[written..];
                buffer.state = match (remaining.len(), &buffer.state) {
                    (0, PumpOutput::DrainingStaged(_)) => {
                        PumpOutput::Ended(PtyOutputEnd::DrainTimeout)
                    }
                    (0, _) => PumpOutput::Reading,
                    (len, PumpOutput::DrainingStaged(_)) => PumpOutput::DrainingStaged(len),
                    (len, _) => PumpOutput::Staged(len),
                };
                written
            };
            if written != 0 && !pending_read.swap(true, Ordering::AcqRel) {
                consumer.notify();
            }
            if remaining.is_empty() {
                break;
            }
            // A staged suffix means the ring was full at unlock. A read
            // or shutdown before park leaves a wake token for this wait.
            match space {
                Some(space) => space.notified().await,
                None => thread::park(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::time::Duration;
    use std::time::Instant;

    use super::test_support::TEST_GEOMETRY;
    use super::test_support::read_output_until;
    use super::writer::tests::SendBytes;
    use super::*;

    #[test]
    fn child_that_exits_during_startup_gets_a_full_drain_window() {
        let reader = PtyReader {
            pump_wake: Arc::new(OnceLock::from(thread::current())).into(),
            #[cfg(windows)]
            pump: None,
            stop_pump: Arc::default(),
            pending_read: Arc::default(),
            output: Arc::default(),
            child_exited_at: Arc::default(),
            exit_drain: ExitDrain::default(),
            disable_input: None,
            close_legacy_console: None,
            cancel_native_read: None,
        };
        let started = Instant::now();
        assert_eq!(reader.next_exit_drain_deadline(started, started), None);
        reader
            .child_exited_at
            .set(started - Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            reader.next_exit_drain_deadline(started, started),
            Some(started + EXIT_DRAIN_TIMEOUT)
        );
    }

    fn console_drain_test_reader(
        close: impl FnOnce() + Send + Sync + 'static,
        legacy: bool,
        started: Instant,
        tail: &'static [u8],
    ) -> (PtyReader, mpsc::Sender<()>, thread::JoinHandle<()>) {
        struct DelayedRead {
            started: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
            tail: &'static [u8],
        }

        impl Read for DelayedRead {
            fn read(
                &mut self,
                buf: &mut [u8],
            ) -> io::Result<usize> {
                let Some(started) = self.started.take() else {
                    return Ok(0);
                };
                started.send(()).unwrap();
                self.release.recv_timeout(TEST_TIMEOUT).unwrap();
                buf[..self.tail.len()].copy_from_slice(self.tail);
                Ok(self.tail.len())
            }
        }

        let (entered_read, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let input = DelayedRead {
            started: Some(entered_read),
            release: release_rx,
            tail,
        };
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pending_read = Arc::new(AtomicBool::new(false));
        let output = Arc::new(parking_lot::Mutex::new(OutputBuffer::default()));
        let pump = {
            let stop_pump = stop_pump.clone();
            let pending_read = pending_read.clone();
            let output = output.clone();
            thread::spawn(move || {
                pump_reader(
                    started,
                    input,
                    Arc::default(),
                    pending_read,
                    stop_pump,
                    &output,
                    &OnceLock::from(started),
                    || {},
                );
            })
        };
        entered_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        let signal: ReaderSignal = Box::new(close);
        let (close_legacy_console, cancel_native_read) = if legacy {
            (Some(signal), None)
        } else {
            (None, Some(signal))
        };
        let reader = PtyReader {
            pump_wake: Arc::new(OnceLock::from(pump.thread().clone())).into(),
            #[cfg(windows)]
            pump: None,
            stop_pump,
            pending_read,
            output,
            child_exited_at: Arc::new(OnceLock::from(started)),
            exit_drain: ExitDrain::default(),
            disable_input: None,
            close_legacy_console,
            cancel_native_read,
        };
        (reader, release, pump)
    }

    #[test]
    fn legacy_exit_can_drain_an_in_flight_read_and_reach_eof() {
        let (close, close_rx) = mpsc::channel();
        let started = Instant::now();
        let (mut reader, release, pump) =
            console_drain_test_reader(move || close.send(()).unwrap(), true, started, b"tail");
        let idle = started + EXIT_DRAIN_TIMEOUT;
        assert!(!reader.advance_exit_drain(started, started, true, idle));
        close_rx.try_recv().unwrap();
        assert_eq!(reader.output_end(), None);
        assert_eq!(
            reader.next_exit_drain_deadline(started, started),
            Some(idle + LEGACY_CLOSE_GRACE)
        );
        release.send(()).unwrap();
        pump.join().unwrap();
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::Eof));
        let mut buf = [0; 8];
        assert_eq!(reader.read(&mut buf), 4);
        assert_eq!(&buf[..4], b"tail");
    }

    #[test]
    fn completed_output_is_drained_across_multiple_reads() {
        const TAIL: [u8; 1536] = [b'x'; 1536];
        let (mut reader, release, pump) =
            console_drain_test_reader(|| {}, false, Instant::now(), &TAIL);
        release.send(()).unwrap();
        pump.join().unwrap();
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::Eof));

        let output = read_output_until(&mut reader, TEST_TIMEOUT, |_, _| false);
        assert_eq!(output, TAIL);
    }

    #[test]
    fn legacy_close_grace_cannot_extend_the_hard_drain_limit() {
        let (close, close_rx) = mpsc::channel();
        let started = Instant::now();
        let (mut reader, release, pump) =
            console_drain_test_reader(move || close.send(()).unwrap(), true, started, b"tail");
        let hard_limit = started + EXIT_DRAIN_LIMIT;
        let idle = hard_limit - Duration::from_millis(20);
        let last_output = idle - EXIT_DRAIN_TIMEOUT;
        assert!(!reader.advance_exit_drain(started, last_output, true, idle));
        close_rx.try_recv().unwrap();
        assert_eq!(
            reader.next_exit_drain_deadline(started, last_output),
            Some(hard_limit)
        );
        assert!(reader.advance_exit_drain(started, idle, false, hard_limit));
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        assert_eq!(reader.next_exit_drain_deadline(started, idle), None);
        release.send(()).unwrap();
        pump.join().unwrap();
        assert_eq!(reader.read(&mut [0; 8]), 0);
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
    }

    #[test]
    fn forced_cutoff_cancels_reads_for_a_released_console() {
        let (cancel, cancel_rx) = mpsc::channel();
        let started = Instant::now();
        let (mut reader, release, pump) =
            console_drain_test_reader(move || cancel.send(()).unwrap(), false, started, b"tail");
        let idle = started + EXIT_DRAIN_TIMEOUT;
        assert!(reader.advance_exit_drain(started, started, true, idle));
        cancel_rx.try_recv().unwrap();
        release.send(()).unwrap();
        pump.join().unwrap();
        assert_eq!(reader.read(&mut [0; 8]), 0);
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
    }

    #[test]
    fn pump_rejects_late_bytes_without_waiting_for_the_consumer() {
        let now = Instant::now();
        let exited = now - EXIT_DRAIN_LIMIT;
        for (started, expected, end) in [
            (now, b"prefixtail".as_slice(), PtyOutputEnd::Eof),
            (exited, b"prefix".as_slice(), PtyOutputEnd::DrainTimeout),
        ] {
            let (mut reader, release, pump) =
                console_drain_test_reader(|| {}, false, exited, b"tail");
            reader.output.lock().bytes.extend(b"prefix");
            reader.begin_exit_drain_window(started);
            release.send(()).unwrap();
            pump.join().unwrap();
            assert_eq!(reader.output_end(), Some(end));
            let bytes = read_output_until(&mut reader, TEST_TIMEOUT, |_, _| false);
            assert_eq!(bytes, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_working_directory_is_rejected_before_spawn() {
        let cwd =
            std::env::temp_dir().join(format!("term41-removed-pty-cwd-{}", std::process::id()));
        std::fs::create_dir(&cwd).unwrap();
        assert!(cwd.is_dir());
        std::fs::remove_dir(&cwd).unwrap();
        let environment = [
            ("HOME".into(), std::env::temp_dir().into_os_string()),
            ("SHELL".into(), "/bin/bash".into()),
        ];
        for expected in [io::ErrorKind::NotFound, io::ErrorKind::NotADirectory] {
            if expected == io::ErrorKind::NotADirectory {
                std::fs::File::create_new(&cwd).unwrap();
            }
            for command in [None, Some(vec!["/bin/pwd".into()])] {
                let result = Pty::spawn_with_options(
                    1_u64,
                    TEST_GEOMETRY,
                    PtyLaunchOptions {
                        command: command.map(LaunchCommand::Argv),
                        environment: Some(&environment),
                        shell_hooks: true,
                        cwd: Some(cwd.clone()),
                        ..PtyLaunchOptions::default()
                    },
                    ConsumerWake::default(),
                    |_, _| {},
                );
                assert!(matches!(result, Err(error) if error.kind() == expected));
            }
        }
        std::fs::remove_file(cwd).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_spawn_does_not_fall_back_from_a_removed_working_directory() {
        let cwd =
            std::env::temp_dir().join(format!("term41-native-pty-cwd-{}", std::process::id()));
        std::fs::create_dir(&cwd).unwrap();
        let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/pwd");
        command.current_dir(&cwd).env("HOME", std::env::temp_dir());
        assert!(cwd.is_dir());
        std::fs::remove_dir(&cwd).unwrap();
        assert_eq!(
            unix::spawn(command, slave, None).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_native_spawns_can_resolve_missing_shell_and_home() {
        let barrier = std::sync::Barrier::new(8);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
                    let argv = ["/bin/sh", "-c", "test -n \"$SHELL\" && test -d ."]
                        .map(OsString::from)
                        .to_vec();
                    let (command, _) =
                        shell_command(Some(LaunchCommand::Argv(argv)), false, Some(&[]), None)
                            .unwrap();
                    let mut child = unix::spawn(command, slave, None).unwrap();
                    assert!(child.wait().unwrap().success());
                });
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_script_with_a_missing_interpreter_fails_during_spawn() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("term41-pty-interpreter-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("script");
        std::fs::write(&script, b"#!/term41-test-nonexistent-interpreter\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![script.into_os_string()])),
                cwd: Some(dir.clone()),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            |_, _| {},
        );
        std::fs::remove_dir_all(dir).unwrap();
        let Err(error) = result else {
            panic!("spawn succeeded despite a missing interpreter");
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.downcast::<ChildStartedError>().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn executable_with_separator_uses_launch_directory_and_bare_name_uses_path() {
        use std::os::unix::fs::symlink;

        let cwd = std::env::temp_dir().join(format!("term41-pty-exe-{}", std::process::id()));
        std::fs::create_dir_all(cwd.join("tools")).unwrap();
        std::fs::create_dir_all(cwd.join("lookup/tools")).unwrap();
        symlink("/bin/true", cwd.join("tools/check")).unwrap();
        symlink("/bin/false", cwd.join("lookup/tools/check")).unwrap();
        symlink("/bin/false", cwd.join("lookup/check")).unwrap();
        for (command, success) in [
            ("tools/check", true),
            ("./tools/check", true),
            ("check", false),
        ] {
            let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
            let (command, _) = shell_command(
                Some(LaunchCommand::Argv(vec![command.into()])),
                false,
                Some(&[("PATH".into(), "lookup".into())]),
                Some(&cwd),
            )
            .unwrap();
            let mut child = unix::spawn(command, slave, None).unwrap();
            assert_eq!(child.wait().unwrap().success(), success);
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn final_output_cutoff_discards_queued_input_and_preserves_buffered_output() {
        struct BackpressuredWriter {
            attempted: mpsc::Sender<Vec<u8>>,
            release: mpsc::Receiver<()>,
        }

        impl Write for BackpressuredWriter {
            fn write(
                &mut self,
                data: &[u8],
            ) -> io::Result<usize> {
                self.attempted.send(data.to_vec()).unwrap();
                self.release.recv_timeout(TEST_TIMEOUT).unwrap();
                Err(io::ErrorKind::WouldBlock.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (attempted, attempts) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let mut writer = PtyWriter::spawn(BackpressuredWriter {
            attempted,
            release: released,
        })
        .unwrap();
        let started = Instant::now();
        let mut reader = PtyReader {
            pump_wake: Arc::new(OnceLock::from(thread::current())).into(),
            #[cfg(windows)]
            pump: None,
            stop_pump: Arc::default(),
            pending_read: Arc::default(),
            output: Arc::new(parking_lot::Mutex::new(OutputBuffer {
                bytes: b"final output".iter().copied().collect(),
                state: PumpOutput::Reading,
                consumer_started: None,
            })),
            child_exited_at: Arc::new(OnceLock::from(started)),
            exit_drain: ExitDrain::default(),
            disable_input: Some(Box::new(writer.input_shutdown())),
            close_legacy_console: None,
            cancel_native_read: None,
        };

        assert!(!reader.advance_exit_drain(started, started, true, started));
        writer.write(b"first").unwrap();
        assert_eq!(attempts.recv_timeout(TEST_TIMEOUT).unwrap(), b"first");
        writer.write(b"queued").unwrap();
        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"held after paste").unwrap();
        let reservation = writer.reserve_write(1).unwrap();

        assert!(reader.advance_exit_drain(started, started, true, started + EXIT_DRAIN_TIMEOUT));
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            writer
                .write_reserved(reservation, b"!", false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(held.discarded());
        release.send(()).unwrap();
        assert_eq!(
            attempts.recv_timeout(TEST_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let mut output = [0; 12];
        assert_eq!(reader.read(&mut output), output.len());
        assert_eq!(&output, b"final output");
    }

    #[test]
    fn a_fatal_read_preserves_buffered_output_and_closes_input() {
        let (send, receive) = mpsc::channel();
        let mut writer = PtyWriter::spawn(SendBytes(send)).unwrap();
        writer.write(b"before").unwrap();
        assert_eq!(receive.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
        let output = parking_lot::Mutex::new(OutputBuffer::default());
        let source = io::Cursor::new(b"prefix");
        struct BrokenReader<R>(R, usize);
        impl<R: Read> Read for BrokenReader<R> {
            fn read(
                &mut self,
                buffer: &mut [u8],
            ) -> io::Result<usize> {
                if self.1 == 0 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let len = buffer.len().min(self.1);
                let count = self.0.read(&mut buffer[..len])?;
                self.1 -= count;
                Ok(count)
            }
        }
        pump_reader(
            Instant::now(),
            BrokenReader(source, 6),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            &output,
            &OnceLock::new(),
            writer.input_shutdown(),
        );
        let output = output.into_inner();
        assert_eq!(output.bytes, b"prefix".as_slice());
        assert!(matches!(
            output.state,
            PumpOutput::Ended(PtyOutputEnd::ReadFailed)
        ));
        assert_eq!(
            writer.write(b"after").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(receive.try_recv().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn default_shell_without_hooks_uses_windows_default_program() {
        let (builder, hooks) = shell_command(None, false, None, None).unwrap();

        assert!(builder.is_default_prog());
        assert!(hooks.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_cmd_default_ignores_shell_when_selecting_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let pwsh = dir.path().join("pwsh.exe");
        std::fs::File::create(&pwsh).unwrap();
        let mut environment = vec![
            ("SHELL".into(), pwsh.into_os_string()),
            ("PATH".into(), dir.path().into()),
        ];
        let (plain, _) = shell_command(None, false, Some(&environment), Some(dir.path())).unwrap();
        let system_cmd = plain.default_shell_path().unwrap();
        assert_eq!(
            std::path::Path::new(&system_cmd).file_name(),
            Some(OsStr::new("cmd.exe"))
        );

        for comspec in [None, Some("cmd"), Some("cmd.exe")] {
            environment.truncate(2);
            environment.extend(comspec.map(|value| ("ComSpec".into(), value.into())));
            let (builder, hooks) =
                shell_command(None, true, Some(&environment), Some(dir.path())).unwrap();
            assert!(builder.is_default_prog());
            assert!(hooks.is_none());
            assert_eq!(builder.default_shell_path().unwrap(), system_cmd);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_powershell_hooks_use_resolved_comspec() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        let pwsh = tools.join("pwsh.exe");
        std::fs::File::create(&pwsh).unwrap();
        let absolute = tools.join("pwsh");

        for comspec in [
            OsStr::new("pwsh"),
            OsStr::new(r".\tools\pwsh"),
            absolute.as_os_str(),
        ] {
            let environment = [
                ("SHELL".into(), "cmd.exe".into()),
                ("CoMsPeC".into(), comspec.into()),
                ("PATH".into(), "tools".into()),
                ("PATHEXT".into(), ".exe".into()),
            ];
            let (plain, _) =
                shell_command(None, false, Some(&environment), Some(dir.path())).unwrap();
            let (hooked, hooks) =
                shell_command(None, true, Some(&environment), Some(dir.path())).unwrap();
            let resolved = plain.default_shell_path().unwrap();
            assert_eq!(std::path::Path::new(&resolved), pwsh);
            assert_eq!(hooks.unwrap().command().program, resolved);
            assert_eq!(hooked.get_argv().first(), Some(&resolved));
            assert!(hooked.get_env("TERM41_POWERSHELL_HOOK").is_some());
        }
    }

    #[cfg(unix)]
    #[test]
    fn stale_inherited_shell_uses_account_shell_with_hooks() {
        const CHILD: &str = "TERM41_TEST_STALE_INHERITED_SHELL";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::stale_inherited_shell_uses_account_shell_with_hooks",
                ])
                .current_dir(dir.path())
                .env(CHILD, "1")
                .env("HOME", dir.path())
                .env("SHELL", dir.path().join("fish"))
                .env_remove("POSIXLY_CORRECT")
                .env_remove("SHELLOPTS")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let (account, _) =
            shell_command(None, false, Some(&[]), Some(std::path::Path::new("/"))).unwrap();
        let expected = account.get_program();
        let (plain, _) = shell_command(None, false, None, None).unwrap();
        assert_eq!(plain.get_program(), expected);
        let (hooked, hooks) = shell_command(None, true, None, None).unwrap();
        match hooks41::detect_shell_path(Some(expected)) {
            hooks41::ShellDetection::Supported { .. } => {
                assert_eq!(hooks.unwrap().command().program, expected);
                assert_eq!(hooked.get_program(), expected);
                assert_eq!(command_env(&hooked, "SHELL"), Some(expected));
            }
            _ => {
                assert!(hooks.is_none());
                assert_eq!(hooked.get_program(), expected);
                assert_eq!(hooked.get_args().len(), 0);
            }
        }
        let result = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                shell_hooks: true,
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            |_, _| {},
        );
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_shell_resolves_using_launch_directory_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(cwd.join("tools")).unwrap();
        let bash = cwd.join("tools/bash");
        std::os::unix::fs::symlink("/bin/sh", &bash).unwrap();

        for shell in ["bash", "./tools/bash"] {
            let environment = [
                ("SHELL".into(), shell.into()),
                ("PATH".into(), "tools".into()),
                ("HOME".into(), dir.path().into()),
            ];
            let (plain, _) = shell_command(None, false, Some(&environment), Some(&cwd)).unwrap();
            let (hooked, hooks) =
                shell_command(None, true, Some(&environment), Some(&cwd)).unwrap();
            let resolved = plain.get_program();
            assert_eq!(std::path::Path::new(resolved), bash);
            assert_eq!(hooks.unwrap().command().program, resolved);
            assert_eq!(command_env(&hooked, "SHELL"), Some(resolved));
        }
    }

    #[cfg(unix)]
    fn command_env<'a>(
        command: &'a std::process::Command,
        name: &str,
    ) -> Option<&'a OsStr> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value)
    }

    #[cfg(unix)]
    #[test]
    fn bash_hooks_use_the_forwarded_environment() {
        let mut environment = vec![
            ("SHELL".into(), "/bin/bash".into()),
            ("ENV".into(), "forwarded startup".into()),
            ("SHELLOPTS".into(), "pipefail".into()),
            ("BASHOPTS".into(), "extglob:inherit_errexit".into()),
        ];
        let (builder, hooks) = shell_command(None, true, Some(&environment), None).unwrap();
        assert!(hooks.is_some());
        assert_eq!(
            command_env(&builder, "ENV"),
            Some(OsStr::new("${__TERM41_BASH_INIT}"))
        );
        assert_eq!(
            command_env(&builder, "__TERM41_BASH_ENV_VALUE"),
            Some(OsStr::new("forwarded startup"))
        );
        assert_eq!(
            command_env(&builder, "SHELLOPTS"),
            Some(OsStr::new("pipefail"))
        );
        assert_eq!(
            command_env(&builder, "BASHOPTS"),
            Some(OsStr::new("extglob:inherit_errexit"))
        );
        assert_eq!(
            command_env(&builder, "__TERM41_BASH_INHERIT_ERREXIT"),
            Some(OsStr::new("1"))
        );

        environment.push(("POSIXLY_CORRECT".into(), "".into()));
        let (builder, hooks) = shell_command(None, true, Some(&environment), None).unwrap();
        assert!(hooks.is_none());
        assert_eq!(builder.get_args().len(), 0);
        assert_eq!(
            command_env(&builder, "ENV"),
            Some(OsStr::new("forwarded startup"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn explicit_command_ignores_shell_hooks_flag() {
        let environment = [("SHELL".into(), "/missing/bash".into())];
        let (builder, hooks) = shell_command(
            Some(LaunchCommand::Argv(vec![
                "/missing/bash".into(),
                "-i".into(),
            ])),
            true,
            Some(&environment),
            None,
        )
        .unwrap();

        assert_eq!(
            builder.get_argv(),
            &[OsStr::new("/missing/bash"), OsStr::new("-i")]
        );
        assert_eq!(builder.get_env("SHELL"), Some(OsStr::new("/missing/bash")));
        assert!(hooks.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn native_launch_keeps_standard_io_but_does_not_inherit_host_fds() {
        use std::os::fd::FromRawFd;
        use std::os::fd::OwnedFd;

        let source = std::fs::File::open("/dev/null").unwrap();
        let fd = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD, 64) };
        assert!(fd >= 64, "{}", io::Error::last_os_error());
        let inherited = unsafe { OwnedFd::from_raw_fd(fd) };
        assert_eq!(
            unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) },
            0
        );

        let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args([
            "-c",
            &format!("test -t 0 && test -t 1 && test -t 2 && ! test -e /dev/fd/{fd}"),
        ]);
        let mut child = unix::spawn(command, slave, None).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(
            unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) },
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_signal_exit_reports_a_signal_instead_of_an_exit_code() {
        let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "kill -TERM $$"]);
        let mut child = unix::spawn(command, slave, None).unwrap();
        let status = ExitStatus::from(child.wait().unwrap());
        assert!(!status.success());
        assert_eq!(status.exit_code(), 1);
        assert_eq!(status.signal(), Some("Terminated"));
        assert_eq!(status.to_string(), "Terminated by Terminated");
    }

    #[cfg(unix)]
    #[test]
    fn default_shell_without_hooks_is_a_login_shell() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".bash_profile");
        std::fs::write(path, "printf '%s' \"$0\" > login-argv0; exit\n").unwrap();
        let environment = [
            ("SHELL".into(), "/bin/bash".into()),
            ("HOME".into(), dir.path().as_os_str().to_owned()),
        ];
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                environment: Some(&environment),
                cwd: Some(dir.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            move |_, status| exit_tx.send(status).unwrap(),
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(
            std::fs::read(dir.path().join("login-argv0")).unwrap(),
            b"-bash"
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_launch_preserves_forwarded_bytes_cwd_and_child_umask() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let home = dir.path().join(OsString::from_vec(b"home-\xff".to_vec()));
        #[cfg(not(target_os = "linux"))]
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let output = home.join("result");
        let environment = [
            ("HOME".into(), home.as_os_str().to_owned()),
            ("PATH".into(), "/bin".into()),
            ("FORWARDED".into(), OsString::from_vec(b"env-\xfe".to_vec())),
        ];
        let argv = vec![
            "sh".into(),
            "-c".into(),
            "printf '%s|%s|%s' \"$1\" \"$FORWARDED\" \"${TERM_FEATURES-unset}\" > result".into(),
            "fixture".into(),
            OsString::from_vec(b"arg-\xff".to_vec()),
        ];
        let parent_file = |name| {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            file.metadata().unwrap().permissions().mode() & 0o777
        };
        let parent_mode = parent_file("before");
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(argv)),
                environment: Some(&environment),
                umask: Some(0o177),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            move |_, status| exit_tx.send(status).unwrap(),
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"arg-\xff|env-\xfe|unset");
        assert_eq!(
            std::fs::metadata(output).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(parent_file("after"), parent_mode);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_command_ignores_shell_hooks_flag() {
        let environment = [("SHELL".into(), "/missing/bash".into())];
        let (command, hooks) = shell_command(
            Some(LaunchCommand::Argv(vec!["/bin/sh".into(), "-i".into()])),
            true,
            Some(&environment),
            None,
        )
        .unwrap();
        assert_eq!(command.get_program(), "/bin/sh");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["-i"]);
        assert_eq!(
            command_env(&command, "SHELL"),
            Some(OsStr::new("/missing/bash"))
        );
        assert!(hooks.is_none());
    }

    #[cfg(windows)]
    const ARGV_FIXTURE: [&str; 6] = [
        "",
        "two words",
        "a\"b",
        r#"ends with \"#,
        r#"backslash\"quote"#,
        "%PATH% & |",
    ];

    #[cfg(windows)]
    #[test]
    fn conpty_argv_fixture() {
        if std::env::var_os("TERM41_CONPTY_ARGV_FIXTURE").is_none() {
            return;
        }
        let actual: Vec<_> = std::env::args_os().skip(5).collect();
        assert_eq!(actual, ARGV_FIXTURE.map(OsString::from));
        assert_eq!(std::fs::read("cwd marker").unwrap(), b"expected cwd");
        std::process::exit(37);
    }

    #[cfg(windows)]
    #[test]
    fn conpty_launch_preserves_native_argv_environment_and_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("cwd marker"), b"expected cwd").unwrap();
        let mut argv = vec![std::env::current_exe().unwrap().into_os_string()];
        argv.extend(
            ["--exact", "tests::conpty_argv_fixture", "--nocapture", "--"].map(OsString::from),
        );
        argv.extend(ARGV_FIXTURE.map(OsString::from));
        let mut environment: Vec<_> = std::env::vars_os().collect();
        environment.push(("TERM41_CONPTY_ARGV_FIXTURE".into(), "1".into()));
        let (exited, exit) = mpsc::channel();
        let _session = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(argv)),
                environment: Some(&environment),
                cwd: Some(cwd.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            ConsumerWake::default(),
            move |_, status| {
                let _ = exited.send(status.map(|status| status.exit_code()));
            },
        )
        .unwrap();
        assert_eq!(exit.recv_timeout(TEST_TIMEOUT).unwrap(), Some(37));
    }

    #[cfg(windows)]
    #[test]
    fn explicit_cmd_runs_a_quoted_batch_path_with_a_quoted_argument() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("source file.txt"), b"quoted path").unwrap();
        std::fs::write(
            dir.path().join("copy file.cmd"),
            b"@type %1 > \"copied file.txt\"\r\n",
        )
        .unwrap();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Cmd(
                    r#"".\copy file.cmd" "source file.txt""#.into(),
                )),
                shell_hooks: true,
                cwd: Some(dir.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::new()),
            move |id, status| {
                let _ = exit_tx.send((id, status.map(|status| status.exit_code())));
            },
        )
        .unwrap();

        assert_eq!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap(), (42, Some(0)));
        assert_eq!(
            std::fs::read(dir.path().join("copied file.txt")).unwrap(),
            b"quoted path"
        );
    }

    #[test]
    fn child_exit_calls_watcher_callback_with_tab_id() {
        #[cfg(unix)]
        let command = ["/bin/sh", "-c", "exit 0"];
        #[cfg(windows)]
        let command = ["cmd.exe", "/C", "exit 0"];
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, _writer, _reader) = Pty::spawn(
            42u64,
            80,
            24,
            8,
            16,
            None,
            Some(command.map(OsString::from).into()),
            None,
            false,
            None,
            Arc::new(OnceLock::new()),
            move |id, status| {
                let _ = exit_tx.send((id, status.map(|status| status.exit_code())));
            },
        )
        .unwrap();

        assert_eq!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap(), (42, Some(0)));
    }

    #[cfg(unix)]
    #[test]
    fn full_output_rings_do_not_block_another_sessions_input() {
        let launch = |script: &str, wake: Arc<Notify>| {
            Pty::spawn_with_options(
                1_u64,
                TEST_GEOMETRY,
                PtyLaunchOptions {
                    command: Some(LaunchCommand::Argv(
                        ["/bin/sh", "-c", script].map(OsString::from).into(),
                    )),
                    ..Default::default()
                },
                wake,
                |_, _| {},
            )
            .unwrap()
        };
        // More stalled consumers than reactor workers. Wait for each ring
        // to fill so the test cannot pass simply by winning a startup race.
        let mut busy: Vec<_> = (0..4)
            .map(|_| launch("exec cat /dev/zero", Arc::default()))
            .collect();
        let deadline = Instant::now() + TEST_TIMEOUT;
        for (_, _, reader) in &mut busy {
            while reader.buffered_output_len() <= MAX_BUFFER {
                assert!(Instant::now() < deadline, "reader did not stage a suffix");
                thread::sleep(Duration::from_millis(1));
            }
        }
        let wake = Arc::new(Notify::new());
        let (_pty, mut writer, mut reader) =
            launch("read -r line; printf 'received:%s' \"$line\"", wake.clone());
        writer.write(b"hello\r").unwrap();
        runtime::io_runtime().unwrap().block_on(async {
            let mut bytes = Vec::new();
            let mut buf = [0; 64];
            loop {
                reader.clear_pending();
                let read = reader.read(&mut buf);
                bytes.extend_from_slice(&buf[..read]);
                if bytes.ends_with(b"received:hello") {
                    break;
                }
                if read == 0 {
                    tokio::time::timeout_at(deadline.into(), wake.notified())
                        .await
                        .expect("no output from the interactive PTY");
                }
            }
        });
    }

    #[test]
    fn native_shell_writes_reads_and_exits() {
        #[cfg(unix)]
        let command = [
            "/bin/sh",
            "-c",
            "printf term41-ready; read -r line; printf 'term41-%s' \"$line\"",
        ];
        #[cfg(windows)]
        let command = ["cmd.exe", "/D", "/Q", "/K", "echo term41-ready"];
        #[cfg(unix)]
        let (input, status) = (b"reply\r".as_slice(), 0);
        #[cfg(windows)]
        let (input, status) = (b"echo term41-r^eply\rexit /B 259\r".as_slice(), 259);
        let (exit_tx, exit_rx) = mpsc::channel();
        let (_pty, mut writer, mut reader) = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::from(thread::current())),
            move |_, status| {
                let _ = exit_tx.send(status.map(|status| status.exit_code()));
            },
        )
        .unwrap();
        let read_until = |reader: &mut PtyReader, marker: &[u8]| {
            let deadline = Instant::now() + TEST_TIMEOUT;
            let mut output = Vec::new();
            loop {
                reader.clear_pending();
                let mut buf = [0; 4096];
                let read = reader.read(&mut buf);
                output.extend_from_slice(&buf[..read]);
                if output.windows(marker.len()).any(|bytes| bytes == marker) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "missing {marker:?} in {output:?}"
                );
                if read == 0 {
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                }
            }
        };
        read_until(&mut reader, b"term41-ready");
        #[cfg(target_os = "linux")]
        assert!(_pty.foreground().process_group().is_some());
        #[cfg(unix)]
        {
            let flags = unsafe { libc::fcntl(_pty.master.lock().as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
        }
        writer.write(input).unwrap();
        read_until(&mut reader, b"term41-reply");
        assert_eq!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap(), Some(status));
        let started = Instant::now();
        let deadline = started + TEST_TIMEOUT + LEGACY_CLOSE_GRACE;
        let mut last_output = started;
        while reader.output_end().is_none() {
            reader.clear_pending();
            let idle = reader.read(&mut [0; 4096]) == 0;
            let now = Instant::now();
            if !idle {
                last_output = now;
            }
            reader.advance_exit_drain(started, last_output, idle, now);
            assert!(now < deadline, "PTY output did not reach EOF");
            if idle && !reader.output_ended() {
                let wake = reader
                    .next_exit_drain_deadline(started, last_output)
                    .map_or(deadline, |wake| wake.min(deadline));
                thread::park_timeout(wake.saturating_duration_since(Instant::now()));
            }
        }
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::Eof));
    }

    #[cfg(unix)]
    #[test]
    fn cutoff_discards_large_descendant_output_with_tab_retained() {
        let dir = tempfile::tempdir().unwrap();
        let command = [
            "/bin/sh",
            "-c",
            r#"
trap '' HUP
(
    while [ ! -f write-late ] && [ -d "$PWD" ]; do sleep 0.02; done
    [ -f write-late ] || exit
    dd if=/dev/zero bs=4096 count=256 2>/dev/null || exit
    : > written
    while [ -d "$PWD" ]; do sleep 0.02; done
) &
printf prefix
"#,
        ];
        let started = Instant::now();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (mut pty, mut writer, mut reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                cwd: Some(dir.path().to_owned()),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::from(thread::current())),
            move |_, status| {
                let _ = exit_tx.send(status);
            },
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );

        let deadline = Instant::now() + TEST_TIMEOUT;
        let cutoff = loop {
            if let Some(cutoff) = reader.next_exit_drain_deadline(started, started)
                && reader.buffered_output_len() == b"prefix".len()
            {
                break cutoff;
            }
            assert!(Instant::now() < deadline, "PTY did not buffer the prefix");
            thread::park_timeout(IO_RETRY_INTERVAL);
        };
        assert!(reader.advance_exit_drain(started, started, true, cutoff));
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        std::fs::File::create_new(dir.path().join("write-late")).unwrap();
        let written = dir.path().join("written");
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !written.is_file() {
            assert!(
                Instant::now() < deadline,
                "descendant could not write after cutoff"
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        assert_eq!(
            read_output_until(&mut reader, TEST_TIMEOUT, |_, _| false),
            b"prefix"
        );
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));

        let pump = pty.pump.take().unwrap();
        assert!(
            !pump.is_finished(),
            "descendant should still hold the slave open"
        );
        drop(pty);
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !pump.is_finished() {
            assert!(
                Instant::now() < deadline,
                "discard continued after tab close"
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        runtime::io_runtime().unwrap().block_on(pump).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn default_shell_accepts_missing_and_relative_comspec() {
        let builder = WindowsCommand::new(LaunchCommand::Argv(Vec::new()), Some(&[]), None);
        let shell = builder.default_shell_path().unwrap();
        let shell = std::path::Path::new(&shell);
        assert!(shell.is_absolute() && shell.is_file());
        let cwd =
            std::env::temp_dir().join(format!("term41-unrelated-cmd-cwd-{}", std::process::id()));
        let relative = cwd.join("relative");
        std::fs::create_dir_all(&relative).unwrap();
        let relative_shell = relative.join("cmd.exe");
        std::fs::copy(shell, &relative_shell).unwrap();
        for (comspec, directory, expected_shell) in [
            (None, cwd.as_path(), shell),
            (Some("cmd.exe"), cwd.as_path(), shell),
            (
                Some(r".\cmd.exe"),
                relative.as_path(),
                relative_shell.as_path(),
            ),
        ] {
            let mut builder = builder.clone();
            builder.set_cwd(directory);
            if let Some(comspec) = comspec {
                builder.env("ComSpec", comspec);
            }
            assert_eq!(
                std::path::Path::new(&builder.default_shell_path().unwrap()),
                expected_shell
            );
            let windows::Session {
                console: _console,
                output: _output,
                mut input,
                process,
                ..
            } = PlatformMaster::spawn(pty_size(TEST_GEOMETRY), builder).unwrap();
            input.write_all(b"exit /B 23\r").unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            let status = loop {
                if let Some(status) = process.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "default shell did not exit");
                thread::park_timeout(IO_RETRY_INTERVAL);
            };
            assert_eq!(status.exit_code(), 23);
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(windows)]
    const DESCENDANT_FIXTURE: [&str; 3] =
        ["--exact", "tests::conpty_descendant_fixture", "--nocapture"];

    #[cfg(windows)]
    #[test]
    #[allow(
        clippy::zombie_processes,
        reason = "the console must outlive its first process"
    )]
    fn conpty_descendant_fixture() {
        if std::env::var_os("TERM41_CONPTY_TEST_PARENT").is_some() {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(DESCENDANT_FIXTURE)
                .env_remove("TERM41_CONPTY_TEST_PARENT")
                .spawn()
                .unwrap();
        } else if let Some(ready) = std::env::var_os("TERM41_CONPTY_TEST_READY") {
            if std::env::var_os("TERM41_CONPTY_TEST_QUIET").is_some() {
                let ready = std::path::PathBuf::from(ready);
                std::fs::File::create_new(&ready).unwrap();
                let probe = ready.with_extension("probe");
                let deadline = Instant::now() + TEST_TIMEOUT * 3;
                while Instant::now() < deadline {
                    if probe.is_file() {
                        let mut stdout = std::io::stdout().lock();
                        let line = [b'x'; 4096];
                        for _ in 0..(1024 * 1024 / line.len()) {
                            stdout.write_all(&line).unwrap();
                            stdout.write_all(b"\r\n").unwrap();
                        }
                        stdout.flush().unwrap();
                        std::fs::File::create_new(ready.with_extension("ack")).unwrap();
                        break;
                    }
                    thread::park_timeout(IO_RETRY_INTERVAL);
                }
                return;
            }
            let deadline = Instant::now() + TEST_TIMEOUT;
            while !std::path::Path::new(&ready).is_file() {
                assert!(Instant::now() < deadline);
                thread::park_timeout(IO_RETRY_INTERVAL);
            }
            println!("descendant-output-after-parent-exit");
        }
    }

    #[cfg(windows)]
    fn spawn_conpty_descendant(
        ready: &std::path::Path,
        quiet: bool,
    ) -> (Pty, PtyWriter, PtyReader) {
        let command = std::iter::once(std::env::current_exe().unwrap().into_os_string())
            .chain(DESCENDANT_FIXTURE.map(OsString::from))
            .collect();
        let mut environment: Vec<_> = std::env::vars_os().collect();
        environment.extend([
            ("TERM41_CONPTY_TEST_PARENT".into(), "1".into()),
            (
                "TERM41_CONPTY_TEST_READY".into(),
                ready.as_os_str().to_owned(),
            ),
        ]);
        if quiet {
            environment.push(("TERM41_CONPTY_TEST_QUIET".into(), "1".into()));
        }
        let (exit_tx, exit_rx) = mpsc::channel();
        let session = Pty::spawn_with_options(
            42u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(command)),
                environment: Some(&environment),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::from(thread::current())),
            move |_, status| exit_tx.send(status).unwrap(),
        )
        .unwrap();
        assert!(
            exit_rx
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .unwrap()
                .success()
        );
        session
    }

    #[cfg(windows)]
    #[test]
    fn conpty_drains_descendant_output_after_the_child_exits() {
        let ready =
            std::env::temp_dir().join(format!("term41-conpty-ready-{}", std::process::id()));
        let (_pty, _writer, mut reader) = spawn_conpty_descendant(&ready, false);
        std::fs::File::create_new(&ready).unwrap();
        let marker = b"descendant-output-after-parent-exit";
        let output = read_output_until(&mut reader, EXIT_DRAIN_TIMEOUT, |_, output| {
            output.windows(marker.len()).any(|bytes| bytes == marker)
        });
        std::fs::remove_file(ready).unwrap();
        assert!(output.windows(marker.len()).any(|bytes| bytes == marker));
    }

    #[cfg(windows)]
    #[test]
    fn conpty_forced_cutoff_stops_delivering_io_with_tab_retained() {
        check_conpty_cutoff(false);
    }

    #[cfg(windows)]
    #[test]
    fn released_conpty_cutoff_keeps_the_descendant_alive() {
        check_conpty_cutoff(true);
    }

    #[cfg(windows)]
    #[test]
    fn conpty_cancellation_signaled_before_read_still_wakes_it() {
        let command = WindowsCommand::new(LaunchCommand::Argv(Vec::new()), None, None);
        let windows::Session {
            console: _console,
            mut output,
            input: _input,
            process,
            ..
        } = PlatformMaster::spawn(pty_size(TEST_GEOMETRY), command).unwrap();
        let process = ChildGuard {
            child: process,
            reaped: false,
        };
        let cancel = output.stop_handle();
        cancel.cancel();
        let (done, result) = mpsc::channel();
        let pump = thread::spawn(move || {
            let mut data = [0; MAX_READ_CHUNK];
            loop {
                match output.read(&mut data) {
                    Ok(read) if read != 0 => {}
                    outcome => {
                        done.send(outcome).unwrap();
                        break;
                    }
                }
            }
        });
        assert!(matches!(
            result.recv_timeout(TEST_TIMEOUT).unwrap(),
            Err(error) if error.kind() == io::ErrorKind::Interrupted
        ));
        pump.join().unwrap();
        drop(process);
    }

    #[cfg(windows)]
    fn check_conpty_cutoff(require_release: bool) {
        let ready = std::env::temp_dir().join(format!(
            "term41-conpty-quiet-{}-{require_release}",
            std::process::id()
        ));
        let (pty, mut writer, mut reader) = spawn_conpty_descendant(&ready, true);
        let (pump, released) = reader.pump.take().unwrap();
        let writer_worker = writer.worker.take().unwrap();
        let (failed_tx, failed_rx) = mpsc::channel();
        writer.notify_write_failure(move |error| failed_tx.send(error).unwrap());
        let deadline = Instant::now() + TEST_TIMEOUT;
        let started = loop {
            reader.clear_pending();
            reader.read(&mut [0; MAX_READ_CHUNK]);
            if ready.is_file()
                && let Some(&exited) = reader.child_exited_at.get()
            {
                break exited;
            }
            assert!(Instant::now() < deadline, "quiet descendant did not start");
            thread::park_timeout(IO_RETRY_INTERVAL);
        };
        std::fs::remove_file(&ready).unwrap();
        if require_release && !released {
            eprintln!("skipping descendant survival check: ReleasePseudoConsole did not succeed");
            return;
        }
        // Let the pump consume the test harness's setup output and enter its
        // next native read while the descendant stays quiet.
        thread::sleep(Duration::from_millis(100));
        assert!(!pump.is_finished());
        let (attempt, attempted) = mpsc::sync_channel(1);
        writer
            .write_with_permission(&vec![b'x'; 4 * 1024 * 1024], move || {
                let _ = attempt.try_send(());
                true
            })
            .unwrap();
        attempted.recv_timeout(TEST_TIMEOUT).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(reader.advance_exit_drain(started, started, false, started + EXIT_DRAIN_LIMIT));
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        let deadline = Instant::now() + TEST_TIMEOUT;
        while (!released && !pump.is_finished()) || !writer_worker.is_finished() {
            reader.read(&mut [0; MAX_READ_CHUNK]);
            assert!(
                Instant::now() < deadline,
                "native PTY I/O stayed blocked after cutoff (reader finished: {}, writer \
                 finished: {})",
                pump.is_finished(),
                writer_worker.is_finished()
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        writer_worker.join().unwrap();
        assert_eq!(failed_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        if require_release {
            pty.resize_to(PtyGeometry {
                cols: 81,
                ..TEST_GEOMETRY
            })
            .unwrap();
            let probe = ready.with_extension("probe");
            let ack = ready.with_extension("ack");
            std::fs::File::create_new(&probe).unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            while !ack.is_file() {
                assert!(
                    Instant::now() < deadline,
                    "descendant exited at the read cutoff"
                );
                thread::park_timeout(IO_RETRY_INTERVAL);
            }
            assert_eq!(reader.buffered_output_len(), 0);
            std::fs::remove_file(probe).unwrap();
            std::fs::remove_file(ack).unwrap();
        }
        drop((pty, writer));
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !pump.is_finished() {
            assert!(
                Instant::now() < deadline,
                "reader remained active after console drop"
            );
            thread::park_timeout(IO_RETRY_INTERVAL);
        }
        pump.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn conpty_startup_rollback_returns_with_transport_undrained() {
        let (finished, done) = mpsc::channel();
        let worker = thread::spawn(move || {
            let command = WindowsCommand::new(
                LaunchCommand::Cmd("for /L %i in (1,1,10000000) do @echo term41-output".into()),
                None,
                None,
            );
            let windows::Session {
                console,
                output,
                input,
                process,
                ..
            } = PlatformMaster::spawn(pty_size(TEST_GEOMETRY), command).unwrap();
            let child = ChildGuard {
                child: process,
                reaped: false,
            };
            // Wait for more than the console startup sequences without draining
            // the pipe.
            let deadline = Instant::now() + TEST_TIMEOUT;
            while output.queued_bytes().unwrap() < 4096 {
                assert!(
                    Instant::now() < deadline,
                    "ConPTY output did not accumulate"
                );
                thread::sleep(Duration::from_millis(1));
            }
            drop(child);
            drop((console, output, input));
            finished.send(()).unwrap();
        });
        done.recv_timeout(TEST_TIMEOUT * 2).unwrap();
        worker.join().unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn closing_native_shell_during_output_reaps_the_child() {
        let (closed, finished) = mpsc::channel();
        let worker = thread::spawn(move || {
            let command = [
                "cmd.exe",
                "/D",
                "/Q",
                "/C",
                "for /L %i in (1,1,10000000) do @echo term41-output",
            ];
            let (exit_tx, exit_rx) = mpsc::channel();
            let (pty, writer, mut reader) = Pty::spawn_with_options(
                42u64,
                TEST_GEOMETRY,
                PtyLaunchOptions {
                    command: Some(LaunchCommand::Argv(command.map(OsString::from).into())),
                    ..PtyLaunchOptions::default()
                },
                Arc::new(OnceLock::from(thread::current())),
                move |_, status| {
                    let _ = exit_tx.send(status);
                },
            )
            .unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            while reader.buffered_output_len() < MAX_BUFFER {
                assert!(
                    Instant::now() < deadline,
                    "expected backpressure from continuous output"
                );
                thread::park_timeout(Duration::from_millis(20));
            }
            drop((reader, writer, pty));
            assert!(exit_rx.recv_timeout(TEST_TIMEOUT).unwrap().is_some());
            closed.send(()).unwrap();
        });
        finished
            .recv_timeout(TEST_TIMEOUT * 3)
            .expect("closing a busy ConPTY must complete");
        worker.join().unwrap();
    }

    fn test_pump(
        source: impl Read + Send + 'static
    ) -> (PtyReader, mpsc::Receiver<()>, thread::JoinHandle<()>) {
        let (done_tx, done_rx) = mpsc::channel();
        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let output = Arc::new(parking_lot::Mutex::new(OutputBuffer::default()));
        let pump_output = output.clone();
        let consumer = thread::current();
        let pump = thread::spawn(move || {
            pump_reader(
                Instant::now(),
                source,
                Arc::new(OnceLock::from(consumer.clone())),
                pump_pending_read,
                pump_stop,
                &pump_output,
                &OnceLock::new(),
                || {},
            );
            consumer.unpark();
            done_tx.send(()).unwrap();
        });
        let reader = PtyReader {
            output,
            child_exited_at: Arc::default(),
            pump_wake: Arc::new(OnceLock::from(pump.thread().clone())).into(),
            #[cfg(windows)]
            pump: None,
            stop_pump,
            pending_read,
            exit_drain: ExitDrain::default(),
            disable_input: None,
            close_legacy_console: None,
            cancel_native_read: None,
        };

        (reader, done_rx, pump)
    }

    // cargo test -p pty-pipe41 --release pump_throughput -- --ignored
    // --nocapture
    #[test]
    #[ignore = "release benchmark for the pump and consumer, excluding native PTY I/O"]
    fn pump_throughput() {
        struct Chunks {
            size: usize,
            remaining: usize,
        }

        impl Read for Chunks {
            fn read(
                &mut self,
                buf: &mut [u8],
            ) -> io::Result<usize> {
                let count = self.size.min(self.remaining);
                buf[..count].fill(b'x');
                self.remaining -= count;
                Ok(count)
            }
        }

        for (size, drain, mib) in [
            (64, MAX_READ_CHUNK, 16),
            (4096, MAX_READ_CHUNK, 256),
            (MAX_READ_CHUNK, 4096, 256),
        ] {
            let mut samples = Vec::new();
            for _ in 0..7 {
                let total = mib * 1024 * 1024;
                let mut buf = vec![0; drain];
                let start = Instant::now();
                let (mut reader, _done, pump) = test_pump(Chunks {
                    size,
                    remaining: total,
                });
                let mut received = 0;
                while received < total {
                    reader.clear_pending();
                    let n = reader.read(&mut buf);
                    if n == 0 {
                        assert!(start.elapsed() < TEST_TIMEOUT);
                        thread::park_timeout(TEST_TIMEOUT);
                    }
                    std::hint::black_box(&buf[..n]);
                    received += n;
                }
                pump.join().unwrap();
                samples.push(start.elapsed());
                assert_eq!(received, total);
                assert_eq!(reader.output_end(), Some(PtyOutputEnd::Eof));
            }
            samples.sort();
            eprintln!(
                "source={size} drain={drain}: {:.1} MiB/s median, {samples:?}",
                mib as f64 / samples[3].as_secs_f64()
            );
        }
    }

    fn wait_for_staged(
        reader: &PtyReader,
        expected: usize,
    ) {
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !matches!(reader.output.lock().state, PumpOutput::Staged(n) if n == expected) {
            assert!(Instant::now() < deadline, "pump did not stage its read");
            thread::yield_now();
        }
    }

    #[test]
    fn freeing_one_byte_at_a_time_resumes_the_full_pump() {
        let bytes: Vec<_> = (0..MAX_BUFFER + 3).map(|i| (i % 251) as u8).collect();
        let (mut reader, done, pump) = test_pump(io::Cursor::new(bytes.clone()));
        for remaining in (1..=3).rev() {
            wait_for_staged(&reader, remaining);
            let mut byte = [0];
            assert_eq!(reader.read(&mut byte), 1);
            assert_eq!(byte[0], bytes[3 - remaining]);
        }
        done.recv_timeout(TEST_TIMEOUT).unwrap();
        pump.join().unwrap();
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::Eof));
        assert_eq!(
            read_output_until(&mut reader, TEST_TIMEOUT, |_, _| false),
            bytes[3..]
        );
    }

    #[test]
    fn dropping_the_reader_wakes_a_full_pump() {
        let (reader, done, pump) = test_pump(io::repeat(b'x'));
        wait_for_staged(&reader, MAX_READ_CHUNK);
        drop(reader);
        done.recv_timeout(TEST_TIMEOUT).unwrap();
        pump.join().unwrap();
    }

    #[test]
    fn closing_a_full_pump_drains_its_staged_chunk() {
        let (mut reader, done_rx, pump) = test_pump(io::repeat(b'x'));
        wait_for_staged(&reader, MAX_READ_CHUNK);
        let mut bytes = 0;
        reader.drain_buffered(|chunk| {
            assert!(chunk.iter().all(|&byte| byte == b'x'));
            bytes += chunk.len();
        });
        assert_eq!(bytes, MAX_BUFFER + MAX_READ_CHUNK);
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
        done_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        pump.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_size_reports_text_area_pixels_on_spawn_and_resize() {
        fn native_size(pty: &Pty) -> (u16, u16, u16, u16) {
            let mut size: libc::winsize = unsafe { std::mem::zeroed() };
            let status =
                unsafe { libc::ioctl(pty.master.lock().as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
            assert_eq!(status, 0, "{}", io::Error::last_os_error());
            (size.ws_col, size.ws_row, size.ws_xpixel, size.ws_ypixel)
        }

        let (pty, _writer, _reader) = Pty::spawn_with_options(
            0u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(
                    ["/bin/sh", "-c", "read -r line"].map(OsString::from).into(),
                )),
                ..PtyLaunchOptions::default()
            },
            Arc::new(OnceLock::new()),
            |_, _| {},
        )
        .unwrap();

        assert_eq!(native_size(&pty), (80, 24, 640, 384));
        let resized = PtyGeometry {
            cols: 100,
            rows: 30,
            ..TEST_GEOMETRY
        };
        pty.resize_to(resized).unwrap();
        assert_eq!(native_size(&pty), (100, 30, 800, 480));
        let new_cells = PtyGeometry {
            cell_width: 9,
            cell_height: 18,
            ..resized
        };
        pty.geometry_resize_handle()(new_cells).unwrap();
        assert_eq!(native_size(&pty), (100, 30, 900, 540));
        pty.resize_to(PtyGeometry {
            cell_width: u32::MAX,
            ..new_cells
        })
        .unwrap();
        assert_eq!(native_size(&pty), (100, 30, u16::MAX, 540));
    }

    #[test]
    fn a_failed_native_resize_leaves_the_size_eligible_for_retry() {
        let mut last_sent = pty_size(TEST_GEOMETRY);
        let requested = pty_size(PtyGeometry {
            cols: 81,
            rows: 25,
            ..TEST_GEOMETRY
        });
        assert!(
            send_pty_size(&mut last_sent, requested, |_| Err(io::Error::other("busy"))).is_err()
        );
        assert_eq!(last_sent, pty_size(TEST_GEOMETRY));
        send_pty_size(&mut last_sent, requested, |size| {
            assert_eq!(size, requested);
            Ok(())
        })
        .unwrap();
        assert_eq!(last_sent, requested);
        send_pty_size(&mut last_sent, requested, |_| panic!("size already sent")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn conpty_resize_caches_the_clamped_cell_dimensions() {
        let mut last_sent = pty_size(TEST_GEOMETRY);
        let requested = pty_size(PtyGeometry {
            cols: u32::MAX,
            rows: 0,
            ..TEST_GEOMETRY
        });
        let clamped = pty_size(PtyGeometry {
            cols: i16::MAX as u32,
            rows: 1,
            ..TEST_GEOMETRY
        });
        send_pty_size(&mut last_sent, requested, |size| {
            assert_eq!(size, clamped);
            Ok(())
        })
        .unwrap();
        assert_eq!(last_sent, clamped);

        let same_native_size = pty_size(PtyGeometry {
            cols: i16::MAX as u32,
            rows: 1,
            cell_width: 1,
            cell_height: 1,
        });
        send_pty_size(&mut last_sent, same_native_size, |_| {
            panic!("size already sent")
        })
        .unwrap();
    }
}

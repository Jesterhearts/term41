#![allow(clippy::too_many_arguments)]

//! PTY process plumbing for `term41`.
//!
//! Spawns a child process in a PTY, splits the master side into
//! read/write/control handles, and pumps output into a bounded ring buffer so
//! huge bursts of PTY output cannot grow memory without limit.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::io::Read;
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
use std::thread;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

#[macro_use]
extern crate log;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::process::Child as PlatformChild;

#[cfg(unix)]
use unix::shell_command;
#[cfg(windows)]
use windows::Command as WindowsCommand;
#[cfg(windows)]
use windows::Console as PlatformMaster;
#[cfg(windows)]
use windows::Process as PlatformChild;

#[cfg(unix)]
type PlatformMaster = pty_process::blocking::Pty;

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
/// Maximum bytes buffered between the PTY pump thread and terminal thread.
pub const MAX_BUFFER: usize = MAX_READ_CHUNK * 2; // 128 KB
// A 64 MiB clipboard read expands to about 86 MiB in an OSC 52 reply.
// Allocate this space only when there is input to queue.
const MAX_QUEUED_INPUT: usize = 128 * 1024 * 1024;
const IO_RETRY_INTERVAL: Duration = Duration::from_millis(20);
const MAX_PASTE_WRITE: usize = 4096;
const INTERRUPT_HEADROOM: usize = 128;

#[cfg_attr(windows, derive(Clone))]
pub enum LaunchCommand {
    Argv(Vec<OsString>),
    #[cfg(windows)]
    Cmd(OsString),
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

/// Read half of a PTY connection. Shares a bounded output ring and the
/// coalesce flag shared with the pump thread. Lives on the terminal thread so
/// PTY data can be drained and parsed without touching the render thread.
pub struct PtyReader {
    pump_thread: Thread,
    #[cfg(all(test, windows))]
    pump: Option<(thread::JoinHandle<()>, bool)>,
    stop_pump: Arc<AtomicBool>,
    /// Coalesce flag shared with the pty-reader thread. The reader
    /// only unparks the consumer thread on the false->true transition, so
    /// a burst of reads produces a single wakeup instead of one per read.
    /// The consumer clears it at the top of its drain.
    pending_read: Arc<AtomicBool>,
    output: Arc<parking_lot::Mutex<OutputBuffer>>,
    child_exited_at: Arc<OnceLock<Instant>>,
    exit_drain: ExitDrain,
    disable_input: Option<ReaderSignal>,
    close_legacy_console: Option<ReaderSignal>,
    cancel_native_read: Option<ReaderSignal>,
    #[cfg(unix)]
    cancel_poll: Option<std::os::unix::net::UnixStream>,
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
}

impl Default for OutputBuffer {
    fn default() -> Self {
        Self {
            bytes: std::collections::VecDeque::with_capacity(MAX_BUFFER),
            state: PumpOutput::Reading,
        }
    }
}

impl PtyReader {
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
                // Startup may have filled the output ring before the consumer
                // started. Allow it a full window to read that output.
                let hard_limit = exited.max(consumer_started) + EXIT_DRAIN_LIMIT;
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
        self.stop_reading();
        true
    }

    fn request_legacy_close(&mut self) {
        if let Some(close) = self.close_legacy_console.take() {
            close();
        }
    }

    fn stop_reading(&mut self) {
        let mut output = self.output.lock();
        let state = match output.state {
            PumpOutput::Reading => PumpOutput::Ended(PtyOutputEnd::DrainTimeout),
            PumpOutput::Staged(remaining) => PumpOutput::DrainingStaged(remaining),
            _ => return,
        };
        if let Some(disable_input) = self.disable_input.take() {
            disable_input();
        }
        output.state = state;
        drop(output);
        self.pump_thread.unpark();
        self.interrupt_native_read();
    }

    fn interrupt_native_read(&mut self) {
        #[cfg(unix)]
        cancel_poll(self.cancel_poll.as_ref());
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
        mut consume: impl FnMut(&[u8]),
    ) {
        self.stop_reading();
        let deadline = Instant::now() + STAGED_OUTPUT_WAIT;
        let mut buf = [0; MAX_READ_CHUNK];
        loop {
            self.clear_pending();
            let ended = self.output_ended();
            let read = self.read(&mut buf);
            if read != 0 {
                consume(&buf[..read]);
            } else if ended || Instant::now() >= deadline {
                break;
            } else {
                thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
    }

    /// Release the coalesce flag so the reader thread is free to unpark us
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
        let read_len = self
            .output
            .lock()
            .bytes
            .read(buf)
            .expect("read from memory");
        if read_len != 0 {
            self.pump_thread.unpark();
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
        self.pump_thread.unpark();
        self.interrupt_native_read();
    }
}

/// PTY resize and child lifetime control, owned by the render thread.
pub struct Pty {
    master: Arc<parking_lot::Mutex<PlatformMaster>>,
    sent_size: Arc<parking_lot::Mutex<PtySize>>,
    stop_child: Arc<AtomicBool>,
    child_watcher: Thread,
    #[cfg(target_os = "linux")]
    cancel_child_poll: Option<std::os::unix::net::UnixStream>,
    _hooks: Option<hooks41::InstalledHooks>,
}

#[derive(Clone)]
pub struct PtyForeground {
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

/// Producer for the bounded PTY input queue.
pub struct PtyWriter {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    capacity: usize,
    pump: Thread,
    #[cfg(all(test, windows))]
    worker: Option<thread::JoinHandle<()>>,
}

/// Space owned by a follow-up input message until it is sent or dropped.
pub struct WriteReservation {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    bytes: usize,
}

impl Drop for WriteReservation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.queue.lock().reserved -= self.bytes;
        }
    }
}

#[repr(u8)]
enum DeliveryState {
    Held,
    Released,
    Discarded,
}

#[derive(Clone, Default)]
pub struct InputDelivery(Option<Arc<TrackedDelivery>>);

struct TrackedDelivery {
    state: AtomicU8,
    queue: Weak<parking_lot::Mutex<WriterQueue>>,
}

impl InputDelivery {
    fn held(queue: &Arc<parking_lot::Mutex<WriterQueue>>) -> Self {
        Self(Some(Arc::new(TrackedDelivery {
            state: AtomicU8::new(DeliveryState::Held as u8),
            queue: Arc::downgrade(queue),
        })))
    }

    fn belongs_to(
        &self,
        queue: &Arc<parking_lot::Mutex<WriterQueue>>,
    ) -> bool {
        self.0
            .as_ref()
            .is_none_or(|delivery| delivery.queue.as_ptr() == Arc::as_ptr(queue))
    }

    fn pending(&self) -> bool {
        self.is(DeliveryState::Held)
    }

    fn is(
        &self,
        state: DeliveryState,
    ) -> bool {
        self.0
            .as_ref()
            .is_some_and(|delivery| delivery.state.load(Ordering::Acquire) == state as u8)
    }

    fn set(
        &self,
        state: DeliveryState,
    ) {
        if let Some(delivery) = &self.0 {
            delivery.state.store(state as u8, Ordering::Release);
        }
    }

    pub fn discarded(&self) -> bool {
        self.is(DeliveryState::Discarded)
    }

    fn matches(
        &self,
        other: &Self,
    ) -> bool {
        self.0
            .as_ref()
            .zip(other.0.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }
}

#[derive(Default)]
struct HeldInput {
    bytes: Vec<u8>,
    delivery: InputDelivery,
}

impl HeldInput {
    fn release(mut self) -> Vec<u8> {
        std::mem::take(&mut self.delivery).set(DeliveryState::Released);
        std::mem::take(&mut self.bytes)
    }
}

impl Drop for HeldInput {
    fn drop(&mut self) {
        self.delivery.set(DeliveryState::Discarded);
    }
}

#[derive(Default)]
struct WriterQueue {
    chunks: VecDeque<WriterChunk>,
    bytes: usize,
    reserved: usize,
    deferred: Option<HeldInput>,
    active_paste: Option<ActivePaste>,
    closed: bool,
    failure: Option<String>,
    on_failure: Option<Box<dyn FnOnce(String) + Send>>,
}

impl WriterQueue {
    fn close(&mut self) {
        self.closed = true;
        self.chunks.clear();
        self.bytes = 0;
        self.deferred = None;
        self.active_paste = None;
    }

    fn available(
        &self,
        capacity: usize,
    ) -> usize {
        self.available_without_deferred(capacity)
            .saturating_sub(self.deferred.as_ref().map_or(0, |input| input.bytes.len()))
    }

    fn available_without_deferred(
        &self,
        capacity: usize,
    ) -> usize {
        capacity.saturating_sub(self.bytes + self.reserved)
    }

    fn has_pending_paste(&self) -> bool {
        self.active_paste
            .as_ref()
            .is_some_and(|paste| !paste.canceled)
            || self.chunks.iter().any(|chunk| chunk.paste.is_some())
    }

    fn finish_chunk(
        &mut self,
        len: usize,
    ) {
        if !self.closed {
            self.bytes -= len;
            if let Some(ActivePaste { held, .. }) = self.active_paste.take() {
                let bytes = held.release();
                if !bytes.is_empty() {
                    self.chunks.push_front(WriterChunk {
                        bytes,
                        permitted: None,
                        paste: None,
                        delivery: InputDelivery::default(),
                    });
                }
            }
        }
    }

    fn cancel_pastes(&mut self) -> Option<usize> {
        let mut first = if let Some(active) = &mut self.active_paste
            && !active.canceled
        {
            active.canceled = true;
            self.bytes -= active.held.bytes.len();
            active.held = HeldInput::default();
            Some(0)
        } else {
            None
        };
        let mut index = 0;
        self.chunks.retain(|chunk| {
            if let Some(paste) = &chunk.paste {
                paste.held.delivery.set(DeliveryState::Discarded);
                self.bytes -= chunk.bytes.len() + paste.held.bytes.len();
                first.get_or_insert(index);
                false
            } else if chunk.delivery.discarded() {
                self.bytes -= chunk.bytes.len();
                false
            } else {
                index += 1;
                true
            }
        });
        first
    }

    fn push_paste(
        &mut self,
        bytes: Vec<u8>,
        paste: WriterPaste,
    ) {
        let (bytes, paste) = if bytes.is_empty() {
            (paste.held.release(), None)
        } else {
            (bytes, Some(paste))
        };
        if !bytes.is_empty() {
            self.bytes += bytes.len() + paste.as_ref().map_or(0, |paste| paste.held.bytes.len());
            self.chunks.push_back(WriterChunk {
                bytes,
                permitted: None,
                paste,
                delivery: InputDelivery::default(),
            });
        }
    }

    fn push(
        &mut self,
        bytes: &[u8],
        permitted: Option<Box<dyn Fn() -> bool + Send>>,
        delivery: InputDelivery,
    ) {
        if bytes.is_empty() {
            return;
        }
        self.bytes += bytes.len();
        if let Some(last) = self.chunks.back_mut()
            && permitted.is_none()
            && last.permitted.is_none()
            && last.paste.is_none()
            && ((delivery.0.is_none() && last.delivery.0.is_none())
                || delivery.matches(&last.delivery))
            && last.bytes.len() + bytes.len() <= MAX_READ_CHUNK
        {
            last.bytes.extend_from_slice(bytes);
        } else {
            self.chunks.push_back(WriterChunk {
                bytes: bytes.to_vec(),
                permitted,
                paste: None,
                delivery,
            });
        }
    }
}

struct WriterChunk {
    bytes: Vec<u8>,
    permitted: Option<Box<dyn Fn() -> bool + Send>>,
    paste: Option<WriterPaste>,
    delivery: InputDelivery,
}

struct ActivePaste {
    canceled: bool,
    held: HeldInput,
}

struct WriterPaste {
    spans: Vec<PasteSpan>,
    held: HeldInput,
}

struct PasteSpan {
    range: Range<usize>,
    frame_len: usize,
}

impl PasteSpan {
    fn new(
        data: &[u8],
        range: Range<usize>,
        bracketed: bool,
    ) -> io::Result<Self> {
        let data = data.get(range.clone()).ok_or(io::ErrorKind::InvalidInput)?;
        let frame_len = if !bracketed {
            0
        } else if data
            .strip_prefix(b"\x1b[200~")
            .is_some_and(|body| body.ends_with(b"\x1b[201~"))
        {
            6
        } else if data
            .strip_prefix(b"\x9b200~")
            .is_some_and(|body| body.ends_with(b"\x9b201~"))
        {
            5
        } else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        Ok(Self { range, frame_len })
    }
}

impl WriterPaste {
    fn new(
        data: &[u8],
        spans: impl IntoIterator<Item = Range<usize>>,
        bracketed: bool,
    ) -> io::Result<Self> {
        let mut checked = Vec::new();
        let mut end = 0;
        for span in spans {
            if span.start < end {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            end = span.end;
            checked.push(PasteSpan::new(data, span, bracketed)?);
        }
        Ok(Self {
            spans: checked,
            held: HeldInput::default(),
        })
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
    /// `data_thread` is the thread that consumes PTY output (the terminal
    /// thread). The PTY pump thread unparks it when new data arrives.
    ///
    /// `child_exited` is called on the child-watcher thread after the child
    /// exits.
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
        data_thread: Arc<OnceLock<Thread>>,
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
        data_thread: Arc<OnceLock<Thread>>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        Self::spawn_command(
            tab_id,
            cols,
            rows,
            cell_width,
            cell_height,
            term_features,
            command.map(LaunchCommand::Argv),
            environment,
            shell_hooks,
            cwd,
            umask,
            data_thread,
            child_exited,
        )
    }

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
        data_thread: Arc<OnceLock<Thread>>,
        child_exited: impl FnOnce(TabId, Option<ExitStatus>) + Send + 'static,
    ) -> io::Result<(Self, PtyWriter, PtyReader)>
    where
        TabId: Send + 'static + Into<u64>,
    {
        let start_time = std::time::Instant::now();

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

        let size = pty_size(cols, rows, cell_width, cell_height);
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
        let (reader, writer, cancel_reader_poll) = unix_master_io(&master)?;
        let output = Arc::new(parking_lot::Mutex::new(OutputBuffer::default()));
        #[cfg(unix)]
        let (child, pty_writer) = {
            let pty_writer = PtyWriter::spawn(writer)?;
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
        let pty_writer = PtyWriter::spawn_with_input(writer, MAX_QUEUED_INPUT, true)
            .map_err(child_started_error)?;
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

        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let pump_output = output.clone();
        let disable_input = pty_writer.input_shutdown();
        let disable_pump_input = disable_input.clone();
        let child_exited_at = Arc::new(OnceLock::new());
        let watcher_exited_at = child_exited_at.clone();
        let child_consumer = data_thread.clone();

        // The pump thread unparks the data consumer (terminal thread) when
        // new bytes arrive.
        let pump = thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut reader = reader;
                pump_reader(
                    start_time,
                    &mut reader,
                    data_thread.clone(),
                    pump_pending_read,
                    pump_stop,
                    &pump_output,
                    disable_pump_input,
                );
                if let Some(consumer) = data_thread.get() {
                    consumer.unpark();
                }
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
            pump_thread: pump.thread().clone(),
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
            #[cfg(unix)]
            cancel_poll: Some(cancel_reader_poll),
        };

        let stop_child = Arc::new(AtomicBool::new(false));
        let stop = stop_child.clone();
        #[cfg(target_os = "linux")]
        let (child_exit_poll, cancel_child_poll) = child_exit_poll(&child)
            .map_or((None, None), |(exit, read, cancel)| {
                (Some((exit, read)), Some(cancel))
            });
        let lifetime = ChildWatcherLifetime::new();
        let child_watcher = thread::Builder::new()
            .name("child-watcher".into())
            .spawn(move || {
                let _lifetime = lifetime;
                let status = watch_child(
                    child,
                    &stop,
                    #[cfg(target_os = "linux")]
                    child_exit_poll,
                );
                child_exited(tab_id, status);
                let _ = watcher_exited_at.set(Instant::now());
                if let Some(consumer) = child_consumer.get() {
                    consumer.unpark();
                }
            })
            .map_err(child_started_error)?
            .thread()
            .clone();

        Ok((
            Self {
                master: Arc::new(parking_lot::Mutex::new(master)),
                sent_size: Arc::new(parking_lot::Mutex::new(size)),
                stop_child,
                child_watcher,
                #[cfg(target_os = "linux")]
                cancel_child_poll,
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
        resize_master(
            &self.master,
            &self.sent_size,
            pty_size(cols, rows, cell_width, cell_height),
        )
    }

    /// Resize from the terminal worker when a VT command changes the text area.
    pub fn resize_handle(&self) -> impl Fn(u32, u32, u32, u32) -> io::Result<()> + Send + use<> {
        let master = self.master.clone();
        let sent_size = self.sent_size.clone();
        move |cols, rows, cell_width, cell_height| {
            resize_master(
                &master,
                &sent_size,
                pty_size(cols, rows, cell_width, cell_height),
            )
        }
    }

    pub fn is_current_size(
        &self,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> bool {
        *self.sent_size.lock() == pty_size(cols, rows, cell_width, cell_height)
    }

    pub fn foreground(&self) -> PtyForeground {
        PtyForeground {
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
        self.child_watcher.unpark();
        #[cfg(target_os = "linux")]
        cancel_poll(self.cancel_child_poll.as_ref());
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

fn watch_child(
    mut child: ChildGuard,
    stop: &AtomicBool,
    #[cfg(target_os = "linux")] mut exit_poll: Option<(
        std::os::fd::OwnedFd,
        std::os::unix::net::UnixStream,
    )>,
) -> Option<ExitStatus> {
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
                    Ok(None) => thread::park_timeout(poll_interval),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        child.reaped = true;
                        return None;
                    }
                }
            }
            return None;
        }
        #[cfg(target_os = "linux")]
        if let Some((exit, cancel)) = &exit_poll {
            match poll_input(exit, cancel) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => exit_poll = None,
            }
        }
        thread::park_timeout(poll_interval);
    }
}

#[cfg(target_os = "linux")]
fn child_exit_poll(
    child: &ChildGuard
) -> Option<(
    std::os::fd::OwnedFd,
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
)> {
    use std::os::fd::FromRawFd;
    use std::os::unix::net::UnixStream;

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
    let (read, cancel) = UnixStream::pair().ok()?;
    Some((exit, read, cancel))
}

impl PtyWriter {
    /// Report permanent native write failures, including one before
    /// registration.
    pub fn notify_write_failure(
        &self,
        notify: impl FnOnce(String) + Send + 'static,
    ) {
        let mut queue = self.queue.lock();
        if let Some(failure) = queue.failure.take() {
            drop(queue);
            notify(failure);
        } else {
            queue.on_failure = Some(Box::new(notify));
        }
    }

    /// Returns a callback that rejects new input and stops the writer pump.
    pub fn input_shutdown(&self) -> impl Fn() + Clone + Send + Sync + use<> {
        let queue = self.queue.clone();
        let pump = self.pump.clone();
        move || {
            queue.lock().close();
            pump.unpark();
        }
    }

    #[cfg(any(unix, test))]
    fn spawn(writer: impl Write + Send + 'static) -> io::Result<Self> {
        Self::spawn_with_capacity(writer, MAX_QUEUED_INPUT)
    }

    #[cfg(any(unix, test))]
    fn spawn_with_capacity(
        writer: impl Write + Send + 'static,
        capacity: usize,
    ) -> io::Result<Self> {
        Self::spawn_with_input(writer, capacity, false)
    }

    fn spawn_with_input(
        writer: impl Write + Send + 'static,
        capacity: usize,
        serialize_write: bool,
    ) -> io::Result<Self> {
        let queue = Arc::new(parking_lot::Mutex::new(WriterQueue::default()));
        let reader = WriterQueueReader(queue.clone());
        let worker = thread::Builder::new()
            .name("pty-writer".into())
            .spawn(move || pump_writer(writer, reader, serialize_write))?;
        Ok(Self {
            queue,
            capacity,
            pump: worker.thread().clone(),
            #[cfg(all(test, windows))]
            worker: Some(worker),
        })
    }

    /// Reserve the next position among user inputs. Protocol replies can
    /// still reach the child while the paste is pending.
    pub fn begin_deferred_write(&mut self) -> io::Result<()> {
        let mut queue = self.queue.lock();
        if queue.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if queue.deferred.is_some() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        queue.deferred = Some(HeldInput {
            bytes: Vec::new(),
            delivery: InputDelivery::held(&self.queue),
        });
        Ok(())
    }

    /// Queue one complete input message without waiting for the child to read.
    pub fn write(
        &mut self,
        data: &[u8],
    ) -> io::Result<()> {
        self.write_tracked(data).map(|_| ())
    }

    pub fn write_tracked(
        &mut self,
        data: &[u8],
    ) -> io::Result<InputDelivery> {
        self.enqueue(data, false, None, None, None)
    }

    pub fn write_followup(
        &mut self,
        delivery: &InputDelivery,
        data: &[u8],
        bypass_deferred: bool,
    ) -> io::Result<()> {
        self.enqueue(data, bypass_deferred, None, Some(delivery), None)
            .map(|_| ())
    }

    pub fn reserve_write(
        &mut self,
        bytes: usize,
    ) -> io::Result<WriteReservation> {
        let mut queue = self.queue.lock();
        if queue.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if bytes > queue.available(self.capacity) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        queue.reserved += bytes;
        Ok(WriteReservation {
            queue: self.queue.clone(),
            bytes,
        })
    }

    pub fn write_reserved(
        &mut self,
        reservation: WriteReservation,
        data: &[u8],
        reply: bool,
    ) -> io::Result<()> {
        self.enqueue(data, reply, None, None, Some(reservation))
            .map(|_| ())
    }

    pub fn write_reserved_followup(
        &mut self,
        delivery: &InputDelivery,
        reservation: WriteReservation,
        data: &[u8],
    ) -> io::Result<()> {
        self.enqueue(data, true, None, Some(delivery), Some(reservation))
            .map(|_| ())
    }

    /// Queue a terminal-generated reply without waiting for a pending paste.
    pub fn write_reply(
        &mut self,
        data: &[u8],
    ) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.enqueue(data, true, None, None, None).map(|_| ())
    }

    /// Deliver a sensitive reply only while its recipient is in the foreground.
    /// A foreground check and the following OS write are not atomic.
    pub fn write_foreground_reply(
        &mut self,
        data: &[u8],
        foreground: PtyForeground,
        group: u32,
    ) -> io::Result<()> {
        self.enqueue(
            data,
            true,
            Some(Box::new(move || foreground.process_group() == Some(group))),
            None,
            None,
        )
        .map(|_| ())
    }

    fn enqueue(
        &mut self,
        data: &[u8],
        bypass_deferred: bool,
        permitted: Option<Box<dyn Fn() -> bool + Send>>,
        delivery: Option<&InputDelivery>,
        mut reservation: Option<WriteReservation>,
    ) -> io::Result<InputDelivery> {
        if delivery.is_some_and(|delivery| !delivery.belongs_to(&self.queue))
            || reservation.as_ref().is_some_and(|reservation| {
                !Arc::ptr_eq(&self.queue, &reservation.queue) || data.len() > reservation.bytes
            })
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut queue = self.queue.lock();
        if let Some(reservation) = &mut reservation {
            queue.reserved -= reservation.bytes;
            reservation.bytes = 0;
        }
        if delivery.is_some_and(InputDelivery::discarded) {
            return Ok(InputDelivery::default());
        }
        if queue.closed {
            debug!("Discarding PTY input: writer is closed");
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if reservation.is_none() && data.len() > queue.available(self.capacity) {
            debug!(
                "Discarding {} bytes of PTY input: queue is full",
                data.len()
            );
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let held_delivery = delivery.filter(|delivery| delivery.pending());
        if let Some(deferred) = &mut queue.deferred
            && held_delivery.map_or(!bypass_deferred, |delivery| {
                delivery.matches(&deferred.delivery)
            })
        {
            deferred.bytes.extend_from_slice(data);
            return Ok(deferred.delivery.clone());
        }
        queue.push(data, permitted, held_delivery.cloned().unwrap_or_default());
        drop(queue);
        self.pump.unpark();
        Ok(InputDelivery::default())
    }

    /// Discard held user input without affecting queued protocol replies.
    pub fn cancel_deferred_write(&mut self) -> bool {
        self.queue
            .lock()
            .deferred
            .take()
            .is_some_and(|input| !input.bytes.is_empty())
    }

    pub fn write_edit_paste(
        &mut self,
        data: Vec<u8>,
        span: Range<usize>,
        bracketed: bool,
    ) -> io::Result<InputDelivery> {
        self.write_edit_with_pastes(data, std::iter::once(span), bracketed, None)
    }

    pub fn write_edit_with_pastes(
        &mut self,
        data: Vec<u8>,
        spans: impl IntoIterator<Item = Range<usize>>,
        bracketed: bool,
        predecessor: Option<&InputDelivery>,
    ) -> io::Result<InputDelivery> {
        if predecessor.is_some_and(|delivery| !delivery.belongs_to(&self.queue)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut paste = WriterPaste::new(&data, spans, bracketed)?;
        let mut queue = self.queue.lock();
        if queue.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if predecessor.is_some_and(InputDelivery::discarded) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if queue.deferred.is_some() || data.len() > queue.available(self.capacity) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let delivery = InputDelivery::held(&self.queue);
        paste.held.delivery = delivery.clone();
        queue.push_paste(data, paste);
        drop(queue);
        self.pump.unpark();
        Ok(delivery)
    }

    pub fn has_pending_paste(&self) -> bool {
        self.queue.lock().has_pending_paste()
    }

    /// Send the paste followed by held user input, or discard both if
    /// the transaction no longer fits.
    pub fn finish_deferred_paste(
        &mut self,
        data: &[u8],
        bracketed: bool,
    ) -> io::Result<()> {
        let mut queue = self.queue.lock();
        if queue.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let deferred = queue.deferred.take().unwrap_or_default();
        let mut paste = WriterPaste::new(data, std::iter::once(0..data.len()), bracketed)?;
        if data.len() + deferred.bytes.len() > queue.available(self.capacity) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        paste.held = deferred;
        queue.push_paste(data.to_vec(), paste);
        drop(queue);
        self.pump.unpark();
        Ok(())
    }

    pub fn write_interrupt(
        &mut self,
        data: &[u8],
        release_bytes: usize,
    ) -> io::Result<Option<WriteReservation>> {
        let mut queue = self.queue.lock();
        if queue.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let required = data.len().saturating_add(release_bytes);
        let fits = if required > INTERRUPT_HEADROOM {
            required <= queue.available(self.capacity)
        } else {
            // Pending pastes fit in the base capacity. An interrupt can
            // use headroom only by canceling every pending paste.
            required <= queue.available_without_deferred(self.capacity) || queue.has_pending_paste()
        };
        if !fits {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        queue.deferred = None;
        let position = queue.cancel_pastes();
        if let Some(position) = position {
            queue.bytes += data.len();
            queue.chunks.insert(
                position,
                WriterChunk {
                    bytes: data.to_vec(),
                    permitted: None,
                    paste: None,
                    delivery: InputDelivery::default(),
                },
            );
        } else {
            queue.push(data, None, InputDelivery::default());
        }
        queue.reserved += release_bytes;
        drop(queue);
        self.pump.unpark();
        Ok((release_bytes != 0).then(|| WriteReservation {
            queue: self.queue.clone(),
            bytes: release_bytes,
        }))
    }
}

impl Drop for PtyWriter {
    fn drop(&mut self) {
        self.input_shutdown()();
    }
}

struct WriterQueueReader(Arc<parking_lot::Mutex<WriterQueue>>);

impl Drop for WriterQueueReader {
    fn drop(&mut self) {
        self.0.lock().close();
    }
}

fn pump_writer(
    mut writer: impl Write,
    reader: WriterQueueReader,
    serialize_write: bool,
) {
    'pump: loop {
        let mut queue = reader.0.lock();
        if queue.closed {
            break;
        }
        let Some(mut chunk) = queue.chunks.pop_front() else {
            drop(queue);
            thread::park();
            continue;
        };
        queue.active_paste = chunk.paste.as_mut().map(|paste| ActivePaste {
            canceled: false,
            held: std::mem::take(&mut paste.held),
        });
        drop(queue);

        let mut offset = 0;
        let mut paste_cursor = chunk.paste.as_ref().map(|paste| PasteWriteCursor {
            spans: &paste.spans,
            edit_start: 0,
            cancel_prefix_end: None,
        });
        while offset < chunk.bytes.len() {
            if chunk
                .permitted
                .as_ref()
                .is_some_and(|permitted| !permitted())
            {
                break;
            }
            let queue = reader.0.lock();
            if queue.closed {
                break 'pump;
            }
            let range = match &mut paste_cursor {
                Some(cursor) => {
                    let canceled = queue
                        .active_paste
                        .as_ref()
                        .is_some_and(|paste| paste.canceled);
                    let Some(range) = paste_write_range(cursor, &chunk.bytes, offset, canceled)
                    else {
                        break;
                    };
                    range
                }
                None => offset..(offset + MAX_READ_CHUNK).min(chunk.bytes.len()),
            };
            offset = range.start;
            let result = if serialize_write {
                let result = writer.write(&chunk.bytes[range]);
                drop(queue);
                result
            } else {
                drop(queue);
                writer.write(&chunk.bytes[range])
            };
            match result {
                Ok(0) => {
                    fail_writer(&reader, io::ErrorKind::WriteZero.into());
                    break 'pump;
                }
                Ok(written) => offset += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::park_timeout(IO_RETRY_INTERVAL);
                }
                Err(error) => {
                    fail_writer(&reader, error);
                    break 'pump;
                }
            }
        }
        let len = chunk.bytes.len();
        drop(chunk);
        reader.0.lock().finish_chunk(len);
    }
}

struct PasteWriteCursor<'a> {
    spans: &'a [PasteSpan],
    edit_start: usize,
    cancel_prefix_end: Option<usize>,
}

fn paste_write_range(
    cursor: &mut PasteWriteCursor<'_>,
    bytes: &[u8],
    offset: usize,
    canceled: bool,
) -> Option<Range<usize>> {
    while let [span, rest @ ..] = cursor.spans
        && offset >= span.range.end
    {
        cursor.spans = rest;
        cursor.edit_start = span.range.end;
        cursor.cancel_prefix_end = None;
    }

    let span = cursor.spans.first();
    let range = if let Some(span) = span.filter(|span| offset >= span.range.start) {
        if canceled {
            canceled_paste_range(span, bytes, offset, &mut cursor.cancel_prefix_end)?
        } else {
            offset..span.range.end
        }
    } else {
        let mut end = span.map_or(bytes.len(), |span| span.range.start);
        if canceled {
            end = end.min(paste_edit_key_end(
                &bytes[cursor.edit_start..offset],
                offset,
            ));
        }
        offset..end
    };
    let end = range.end.min(range.start + MAX_PASTE_WRITE);
    (range.start < end).then_some(range.start..end)
}

fn canceled_paste_range(
    span: &PasteSpan,
    bytes: &[u8],
    offset: usize,
    cancel_prefix_end: &mut Option<usize>,
) -> Option<Range<usize>> {
    if offset == span.range.start {
        return None;
    }

    let close = span.range.end - span.frame_len;
    // Finish any partial opening frame or UTF-8 character before skipping to
    // the closing frame. Keep the same boundary across short or retried writes.
    let prefix_end = *cancel_prefix_end.get_or_insert_with(|| {
        let mut boundary = offset.max(span.range.start + span.frame_len);
        while boundary < close && bytes[boundary] & 0xc0 == 0x80 {
            boundary += 1;
        }
        boundary
    });
    if offset < prefix_end {
        Some(offset..prefix_end)
    } else if span.frame_len != 0 {
        Some(offset.max(close)..span.range.end)
    } else {
        None
    }
}

fn paste_edit_key_end(
    bytes: &[u8],
    offset: usize,
) -> usize {
    if bytes.ends_with(b"\x1b[") || bytes.ends_with(b"\x1bO") {
        offset + 1
    } else if bytes.ends_with(b"\x1b") {
        offset + 2
    } else if bytes.iter().rev().take_while(|&&byte| byte == 0x18).count() % 2 == 1 {
        offset + 1
    } else {
        offset
    }
}

fn fail_writer(
    reader: &WriterQueueReader,
    error: io::Error,
) {
    let message = error.to_string();
    let mut queue = reader.0.lock();
    if queue.closed {
        return;
    }
    queue.close();
    if let Some(notify) = queue.on_failure.take() {
        drop(queue);
        notify(message);
    } else {
        debug!("PTY write failed: {message}");
        queue.failure = Some(message);
    }
}

#[cfg(unix)]
fn unix_master_io(
    master: &PlatformMaster
) -> io::Result<(PolledReader, std::fs::File, std::os::unix::net::UnixStream)> {
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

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
    let (wake, cancel) = UnixStream::pair()?;
    Ok((PolledReader { reader, wake }, writer, cancel))
}

#[cfg(unix)]
fn cancel_poll(cancel: Option<&std::os::unix::net::UnixStream>) {
    // Call after setting the stop condition. The peer remains readable
    // permanently, so the poll loop must exit on its next iteration.
    if let Some(cancel) = cancel {
        let _ = cancel.shutdown(std::net::Shutdown::Write);
    }
}

#[cfg(unix)]
fn poll_input(
    input: &impl std::os::fd::AsRawFd,
    cancel: &std::os::unix::net::UnixStream,
) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let mut ready = [
        libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: cancel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: Both descriptors stay live for the duration of poll.
    if unsafe { libc::poll(ready.as_mut_ptr(), ready.len() as _, -1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ready[1].revents == 0)
}

#[cfg(unix)]
struct PolledReader {
    reader: std::fs::File,
    wake: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl Read for PolledReader {
    fn read(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        if !poll_input(&self.reader, &self.wake)? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match self.reader.read(buf) {
            // Unix PTY masters can indicate that the last slave closed with
            // EIO.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(0),
            result => result,
        }
    }
}

fn pump_reader(
    start_time: std::time::Instant,
    mut reader: impl Read,
    consumer_thread: Arc<OnceLock<Thread>>,
    pending_read: Arc<AtomicBool>,
    stop_pump: Arc<AtomicBool>,
    output: &parking_lot::Mutex<OutputBuffer>,
    disable_input: impl FnOnce(),
) {
    let mut buf = [0u8; MAX_READ_CHUNK];
    let mut read = false;

    while !stop_pump.load(Ordering::Acquire) && matches!(output.lock().state, PumpOutput::Reading) {
        let n = match reader.read(&mut buf) {
            Ok(0) => {
                let mut output = output.lock();
                if matches!(output.state, PumpOutput::Reading) {
                    disable_input();
                    output.state = PumpOutput::Ended(PtyOutputEnd::Eof);
                }
                break;
            }
            Ok(n) => n,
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
        {
            let mut output = output.lock();
            // A read still in flight at the deadline cannot publish late bytes.
            if !matches!(output.state, PumpOutput::Reading) {
                break;
            }
            output.state = PumpOutput::Staged(n);
        }
        let mut remaining = &buf[..n];
        while !remaining.is_empty() {
            if stop_pump.load(Ordering::Acquire) {
                return;
            }

            let mut buffer = output.lock();
            let written = (MAX_BUFFER - buffer.bytes.len()).min(remaining.len());
            if written == 0 {
                drop(buffer);
                // Reading or dropping the consumer wakes us. An unpark
                // before park leaves a token, so neither wake can be lost.
                thread::park();
                continue;
            }
            buffer.bytes.extend(&remaining[..written]);
            remaining = &remaining[written..];
            buffer.state = match (remaining.len(), &buffer.state) {
                (0, PumpOutput::DrainingStaged(_)) => PumpOutput::Ended(PtyOutputEnd::DrainTimeout),
                (0, _) => PumpOutput::Reading,
                (len, PumpOutput::DrainingStaged(_)) => PumpOutput::DrainingStaged(len),
                (len, _) => PumpOutput::Staged(len),
            };
            drop(buffer);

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
    fn child_that_exits_during_startup_gets_a_full_drain_window() {
        let reader = PtyReader {
            pump_thread: thread::current(),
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
            #[cfg(unix)]
            cancel_poll: None,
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
    ) -> (PtyReader, mpsc::Sender<()>, thread::JoinHandle<()>) {
        struct DelayedRead {
            started: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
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
                buf[..4].copy_from_slice(b"tail");
                Ok(4)
            }
        }

        let (entered_read, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let input = DelayedRead {
            started: Some(entered_read),
            release: release_rx,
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
            pump_thread: pump.thread().clone(),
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
            #[cfg(unix)]
            cancel_poll: None,
        };
        (reader, release, pump)
    }

    #[test]
    fn legacy_exit_can_drain_an_in_flight_read_and_reach_eof() {
        let (close, close_rx) = mpsc::channel();
        let started = Instant::now();
        let (mut reader, release, pump) =
            console_drain_test_reader(move || close.send(()).unwrap(), true, started);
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
    fn legacy_close_grace_cannot_extend_the_hard_drain_limit() {
        let (close, close_rx) = mpsc::channel();
        let started = Instant::now();
        let (mut reader, release, pump) =
            console_drain_test_reader(move || close.send(()).unwrap(), true, started);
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
            console_drain_test_reader(move || cancel.send(()).unwrap(), false, started);
        let idle = started + EXIT_DRAIN_TIMEOUT;
        assert!(reader.advance_exit_drain(started, started, true, idle));
        cancel_rx.try_recv().unwrap();
        release.send(()).unwrap();
        pump.join().unwrap();
        assert_eq!(reader.read(&mut [0; 8]), 0);
        assert_eq!(reader.output_end(), Some(PtyOutputEnd::DrainTimeout));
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
                let result = Pty::spawn(
                    1_u64,
                    80,
                    24,
                    8,
                    16,
                    None,
                    command,
                    Some(&environment),
                    true,
                    Some(cwd.clone()),
                    Arc::default(),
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
        let (_master, slave) = unix::open(pty_size(80, 24, 8, 16)).unwrap();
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
                    let (_master, slave) = unix::open(pty_size(80, 24, 8, 16)).unwrap();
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
        let result = Pty::spawn(
            1_u64,
            80,
            24,
            8,
            16,
            None,
            Some(vec![script.into_os_string()]),
            None,
            false,
            Some(dir.clone()),
            Arc::default(),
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
            let (_master, slave) = unix::open(pty_size(80, 24, 8, 16)).unwrap();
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
    fn writer_keeps_messages_in_order_across_partial_writes() {
        struct PartialWriter(mpsc::Sender<u8>);
        impl Write for PartialWriter {
            fn write(
                &mut self,
                data: &[u8],
            ) -> io::Result<usize> {
                self.0.send(data[0]).unwrap();
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (send, received) = mpsc::channel();
        let mut writer = PtyWriter::spawn(PartialWriter(send)).unwrap();
        writer.write(b"abc").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"def").unwrap();
        writer.write_reply(b"reply").unwrap();
        for expected in b"abcreply" {
            assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), *expected);
        }
        writer.finish_deferred_paste(b"paste", false).unwrap();
        writer.write(b"ghi").unwrap();
        for expected in b"pastedefghi" {
            assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), *expected);
        }
    }

    #[test]
    fn foreground_change_discards_unsent_reply_bytes() {
        struct PartialWriter {
            sent: mpsc::Sender<u8>,
            recipient_present: Arc<AtomicBool>,
        }
        impl Write for PartialWriter {
            fn write(
                &mut self,
                bytes: &[u8],
            ) -> io::Result<usize> {
                self.sent.send(bytes[0]).unwrap();
                self.recipient_present.store(false, Ordering::Release);
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (sent, received) = mpsc::channel();
        let recipient_present = Arc::new(AtomicBool::new(true));
        let mut writer = PtyWriter::spawn(PartialWriter {
            sent,
            recipient_present: recipient_present.clone(),
        })
        .unwrap();
        writer
            .enqueue(b"drop", true, Some(Box::new(|| false)), None, None)
            .unwrap();
        writer
            .enqueue(
                b"private text",
                true,
                Some(Box::new(move || recipient_present.load(Ordering::Acquire))),
                None,
                None,
            )
            .unwrap();
        writer.write_reply(b"!").unwrap();
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b'p');
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b'!');
    }

    #[test]
    fn rejected_or_canceled_deferred_write_discards_later_input() {
        let (send, received) = mpsc::channel();
        let mut writer = PtyWriter::spawn_with_capacity(SendBytes(send), 4096).unwrap();
        let too_large_with_held_input = vec![0; writer.capacity];

        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        assert_eq!(
            writer
                .finish_deferred_paste(&too_large_with_held_input, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.write_reply(b"reply").unwrap();
        assert!(writer.cancel_deferred_write());
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b"reply");
        writer.write(b"next").unwrap();
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b"next");
    }

    #[test]
    fn large_replies_and_deferred_pastes_keep_their_order() {
        let (send, received) = mpsc::channel();
        let mut writer = PtyWriter::spawn(SendBytes(send)).unwrap();
        let reply = vec![b'r'; 1024 * 1024 + 1];
        let paste = vec![b'p'; 1024 * 1024 + 2];

        writer.begin_deferred_write().unwrap();
        writer.write(b"next").unwrap();
        writer.write_reply(&reply).unwrap();
        writer.finish_deferred_paste(&paste, false).unwrap();

        let mut bytes = Vec::new();
        while bytes.len() < reply.len() + paste.len() + 4 {
            bytes.extend(received.recv_timeout(TEST_TIMEOUT).unwrap());
        }
        let (actual_reply, rest) = bytes.split_at(reply.len());
        let (actual_paste, next) = rest.split_at(paste.len());
        assert_eq!(actual_reply, reply);
        assert_eq!(actual_paste, paste);
        assert_eq!(next, b"next");
    }

    struct SteppedWriter {
        attempted: mpsc::Sender<Vec<u8>>,
        result: mpsc::Receiver<io::Result<usize>>,
    }

    impl Write for SteppedWriter {
        fn write(
            &mut self,
            data: &[u8],
        ) -> io::Result<usize> {
            self.attempted.send(data.to_vec()).unwrap();
            self.result.recv_timeout(TEST_TIMEOUT).unwrap()
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn stepped_writer(
        capacity: usize
    ) -> (
        PtyWriter,
        mpsc::Receiver<Vec<u8>>,
        mpsc::Sender<io::Result<usize>>,
    ) {
        let (attempted, attempts) = mpsc::channel();
        let (respond, result) = mpsc::channel();
        let writer =
            PtyWriter::spawn_with_capacity(SteppedWriter { attempted, result }, capacity).unwrap();
        (writer, attempts, respond)
    }

    #[test]
    fn interrupt_replaces_queued_paste_without_reordering_other_input() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.write(b"before").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
        writer.write_reply(b"reply").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer
            .finish_deferred_paste(b"\x1b[200~paste\x1b[201~", true)
            .unwrap();
        writer.write(b"\r").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"held").unwrap();
        writer.finish_deferred_paste(b"second", false).unwrap();
        writer.write(b"after").unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert_eq!(writer.queue.lock().bytes, b"beforereply\x03\rafter".len());
        respond.send(Ok(6)).unwrap();
        for expected in [b"reply".as_slice(), b"\x03", b"\r", b"after"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn interrupt_skips_a_backpressured_raw_paste_and_preserves_release_reservation() {
        let paste = vec![b'p'; MAX_PASTE_WRITE * 2];
        let (mut writer, attempted, respond) = stepped_writer(paste.len() + 1);
        writer.begin_deferred_write().unwrap();
        let submit = writer.reserve_write(1).unwrap();
        writer.write_reserved(submit, b"\r", false).unwrap();
        writer.finish_deferred_paste(&paste, false).unwrap();
        assert_eq!(writer.queue.lock().available(writer.capacity), 0);
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            paste[..MAX_PASTE_WRITE]
        );
        respond.send(Ok(7)).unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            paste[..MAX_PASTE_WRITE]
        );
        let press = b"\x1b[99;5:1u";
        let release = b"\x1b[99;5:3u";
        let reservation = writer.write_interrupt(press, 64).unwrap().unwrap();
        assert_eq!(writer.queue.lock().bytes, paste.len() + press.len());
        writer.write_reserved(reservation, release, true).unwrap();
        assert_eq!(writer.queue.lock().reserved, 0);
        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        let expected = [press.as_slice(), release].concat();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
        respond.send(Ok(expected.len())).unwrap();
    }

    #[test]
    fn canceled_paste_discards_followups_but_not_independent_input() {
        for active in [false, true] {
            let (mut writer, attempted, respond) = stepped_writer(8192);
            let independent = writer.write_tracked(b"before").unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
            writer.begin_deferred_write().unwrap();
            let held = writer.write_tracked(b"held press").unwrap();
            let release = writer.reserve_write(16).unwrap();
            writer.finish_deferred_paste(b"paste", false).unwrap();
            if active {
                respond.send(Ok(6)).unwrap();
                assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"paste");
            }
            assert!(!held.discarded());
            writer.write_followup(&held, b"held repeat", true).unwrap();
            writer.write(b"ordinary").unwrap();
            writer
                .write_reserved_followup(&held, release, b"held release")
                .unwrap();
            writer.write_interrupt(b"interrupt", 0).unwrap();
            assert!(held.discarded());
            assert!(!independent.discarded());
            let in_flight = if active {
                b"paste".len()
            } else {
                b"before".len()
            };
            assert_eq!(
                writer.queue.lock().bytes,
                in_flight + b"interruptordinary".len()
            );
            let release = writer.reserve_write(16).unwrap();
            writer
                .write_reserved_followup(&held, release, b"late release")
                .unwrap();
            let release = writer.reserve_write(16).unwrap();
            writer
                .write_reserved_followup(&independent, release, b"owed release")
                .unwrap();
            assert_eq!(writer.queue.lock().reserved, 0);
            respond
                .send(if active {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    Ok(6)
                })
                .unwrap();
            writer.write(b"|").unwrap();
            let mut output = Vec::new();
            while !output.ends_with(b"|") {
                let bytes = attempted.recv_timeout(TEST_TIMEOUT).unwrap();
                output.extend_from_slice(&bytes);
                respond.send(Ok(bytes.len())).unwrap();
            }
            assert_eq!(output, b"interruptordinaryowed release|");
        }
    }

    #[test]
    fn released_held_input_keeps_its_followup_through_a_later_paste() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"press").unwrap();
        let release = writer.reserve_write(16).unwrap();
        writer.finish_deferred_paste(b"first", false).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"first");
        respond.send(Ok(5)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"press");
        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"ress");
        writer.begin_deferred_write().unwrap();
        writer.write(b"discard").unwrap();
        writer
            .write_reserved_followup(&held, release, b"release")
            .unwrap();
        writer.finish_deferred_paste(b"second", false).unwrap();
        writer.write_interrupt(b"interrupt", 0).unwrap();
        assert!(!held.discarded());
        respond.send(Ok(4)).unwrap();
        for expected in [b"release".as_slice(), b"interrupt"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn interrupt_drops_only_held_input_of_pastes_not_yet_delivered() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.finish_deferred_paste(b"first", false).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"first");
        respond.send(Ok(5)).unwrap();

        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\r");
        assert!(!writer.has_pending_paste());
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.finish_deferred_paste(b"second", false).unwrap();
        writer.write_reply(b"reply").unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        for expected in [b"\r".as_slice(), b"\x03", b"reply"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn canceled_edit_closes_only_the_paste_in_progress() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let prefix = b"\x01\x0b";
        let first = b"\x1b[200~first\x1b[201~";
        let second = b"\x1b[200~\xc3\xa9\nthird\x1b[201~";
        let boundary = prefix.len() + first.len();
        let delivery = writer
            .write_edit_with_pastes(
                [prefix.as_slice(), first, second, b"\x18\x18"].concat(),
                [prefix.len()..boundary, boundary..boundary + second.len()],
                true,
                None,
            )
            .unwrap();
        writer.write_followup(&delivery, b"\r", true).unwrap();
        for expected in [prefix.as_slice(), first] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), second);
        writer.write_interrupt(b"\x03", 0).unwrap();
        respond.send(Ok(7)).unwrap();
        for expected in [b"\xa9".as_slice(), b"\x1b[201~", b"\x03"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
        assert!(delivery.discarded());
    }

    #[test]
    fn canceled_bracketed_paste_finishes_partial_framing_before_interrupt() {
        for (open, close) in [
            (b"\x1b[200~".as_slice(), b"\x1b[201~".as_slice()),
            (b"\x9b200~", b"\x9b201~"),
        ] {
            let body = "é".repeat(MAX_PASTE_WRITE);
            let paste = [open, body.as_bytes(), close].concat();
            for offset in [0, 1, open.len() + 1, MAX_PASTE_WRITE] {
                let (mut writer, attempted, respond) = stepped_writer(paste.len() + 2);
                writer.begin_deferred_write().unwrap();
                writer.write(b"\r").unwrap();
                writer.finish_deferred_paste(&paste, true).unwrap();
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    paste[..MAX_PASTE_WRITE]
                );
                writer.write_reply(b"!").unwrap();
                writer.write_interrupt(b"\x03", 0).unwrap();
                if offset == 0 {
                    respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
                } else {
                    respond.send(Ok(offset)).unwrap();
                    let mut boundary = offset.max(open.len());
                    if (boundary - open.len()) % 2 != 0 {
                        boundary += 1;
                    }
                    if boundary != offset {
                        assert_eq!(
                            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                            paste[offset..boundary]
                        );
                        respond.send(Ok(boundary - offset)).unwrap();
                    }
                    assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), close);
                    respond.send(Ok(1)).unwrap();
                    assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), close[1..]);
                    respond.send(Ok(close.len() - 1)).unwrap();
                }
                for expected in [b"\x03", b"!"] {
                    assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
                    respond.send(Ok(1)).unwrap();
                }
            }
        }
    }

    #[test]
    fn interrupted_raw_paste_finishes_only_the_partial_utf8_character() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let paste = "a🦀 discarded".as_bytes();
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.finish_deferred_paste(paste, false).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), paste);
        writer.write_reply(b"reply").unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        respond.send(Ok(2)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), &paste[2..5]);
        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), &paste[3..5]);
        respond.send(Ok(2)).unwrap();
        for expected in [b"\x03".as_slice(), b"reply"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn rejected_interrupt_preserves_deferred_input() {
        let (mut writer, attempted, respond) = stepped_writer(16);
        let blocked = b"123456789012345";
        writer.write(blocked).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), blocked);
        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"q").unwrap();

        let result = writer.write_interrupt(b"\x03", 1);
        let still_pending = held.pending();
        writer.finish_deferred_paste(b"", false).unwrap();
        respond.send(Ok(blocked.len())).unwrap();

        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        assert!(still_pending);
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"q");
        respond.send(Ok(1)).unwrap();
    }

    #[test]
    fn rejected_interrupt_preserves_the_editor_paste_and_its_followups() {
        let (mut writer, attempted, respond) = stepped_writer(16);
        let delivery = writer
            .write_edit_paste(b"paste".to_vec(), 0..5, false)
            .unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"paste");
        writer.write_followup(&delivery, b"\r", true).unwrap();
        assert_eq!(
            writer
                .write_interrupt(b"\x03", INTERRUPT_HEADROOM)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock,
        );
        assert!(delivery.pending());
        respond.send(Ok(5)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\r");
        respond.send(Ok(1)).unwrap();
    }

    #[test]
    fn editor_paste_delivery_is_released_on_success_and_scoped_to_its_writer() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let (mut other_writer, _, _) = stepped_writer(8192);
        let delivery = writer
            .write_edit_paste(b"paste".to_vec(), 0..5, false)
            .unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"paste");
        assert!(delivery.pending());
        assert_eq!(
            other_writer
                .write_followup(&delivery, b"never written", true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput,
        );
        writer.write_reply(b"reply").unwrap();
        respond.send(Ok(5)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"reply");
        assert!(!delivery.pending());
        assert!(!delivery.discarded());

        writer.write_followup(&delivery, b"edit", true).unwrap();
        let later = writer
            .write_edit_paste(b"another".to_vec(), 0..7, false)
            .unwrap();
        writer.write_followup(&later, b"\r", true).unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert!(later.discarded());
        assert!(!delivery.discarded());
        respond.send(Ok(5)).unwrap();
        for expected in [b"edit".as_slice(), b"\x03"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn editor_paste_is_queued_as_one_interruptible_edit() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.write(b"before").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
        let edit = b"\x1b[C\x7f\x1b[200~paste\x1b[201~\x1b[D";
        writer
            .write_edit_paste(edit.to_vec(), 4..edit.len() - 3, true)
            .unwrap();
        writer.write(b"after").unwrap();
        assert!(writer.has_pending_paste());
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert!(!writer.has_pending_paste());
        respond.send(Ok(6)).unwrap();
        for expected in [b"\x03".as_slice(), b"after"] {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn interrupt_finishes_a_partial_editor_cursor_key() {
        let edit = b"\x1bOC\x7f\x1b[200~paste\x1b[201~\x1b[D";
        let frame_end = edit.len() - 3;
        for interrupt_suffix in [false, true] {
            let (mut writer, attempted, respond) = stepped_writer(8192);
            writer
                .write_edit_paste(edit.to_vec(), 4..frame_end, true)
                .unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), &edit[..4]);
            let (partial, cleanup) = if interrupt_suffix {
                respond.send(Ok(4)).unwrap();
                assert_eq!(
                    attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
                    &edit[4..frame_end]
                );
                respond.send(Ok(frame_end - 4)).unwrap();
                assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x1b[D");
                (2, b"D".as_slice())
            } else {
                (1, b"OC".as_slice())
            };
            writer.write_interrupt(b"\x03", 0).unwrap();
            respond.send(Ok(partial)).unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), cleanup);
            respond.send(Ok(cleanup.len())).unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x03");
            respond.send(Ok(1)).unwrap();
        }
    }

    #[test]
    fn shutdown_discards_a_canceled_paste_and_its_interrupt() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer
            .finish_deferred_paste(b"\x1b[200~paste\x1b[201~", true)
            .unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            b"\x1b[200~paste\x1b[201~"
        );
        writer.write_interrupt(b"\x03", 0).unwrap();
        writer.input_shutdown()();
        assert_eq!(
            writer.write_interrupt(b"\x03", 0).err().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
        respond.send(Ok(1)).unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    struct SendBytes(mpsc::Sender<Vec<u8>>);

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
            pump_thread: thread::current(),
            #[cfg(windows)]
            pump: None,
            stop_pump: Arc::default(),
            pending_read: Arc::default(),
            output: Arc::new(parking_lot::Mutex::new(OutputBuffer {
                bytes: b"final output".iter().copied().collect(),
                state: PumpOutput::Reading,
            })),
            child_exited_at: Arc::new(OnceLock::from(started)),
            exit_drain: ExitDrain::default(),
            disable_input: Some(Box::new(writer.input_shutdown())),
            close_legacy_console: None,
            cancel_native_read: None,
            #[cfg(unix)]
            cancel_poll: None,
        };

        assert!(!reader.advance_exit_drain(started, started, true, started));
        writer.write(b"first").unwrap();
        assert_eq!(attempts.recv_timeout(TEST_TIMEOUT).unwrap(), b"first");
        writer.write(b"queued").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"held after paste").unwrap();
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
        {
            let queue = writer.queue.lock();
            assert!(queue.chunks.is_empty());
            assert!(queue.deferred.is_none());
            assert_eq!(queue.bytes, 0);
            assert_eq!(queue.reserved, 0);
        }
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

    impl Write for SendBytes {
        fn write(
            &mut self,
            data: &[u8],
        ) -> io::Result<usize> {
            self.0.send(data.to_vec()).unwrap();
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_permanent_write_failure_discards_the_remainder_and_closes_input() {
        struct FailingWriter(mpsc::Sender<Vec<u8>>, bool);
        impl Write for FailingWriter {
            fn write(
                &mut self,
                data: &[u8],
            ) -> io::Result<usize> {
                if std::mem::replace(&mut self.1, true) {
                    return Err(io::Error::other("injected write failure"));
                }
                self.0.send(data[..2].to_vec()).unwrap();
                Ok(2)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (sent, bytes) = mpsc::channel();
        let (notify, failed) = mpsc::channel();
        let mut writer = PtyWriter::spawn(FailingWriter(sent, false)).unwrap();
        writer.notify_write_failure(move |error| notify.send(error).unwrap());
        writer.write(b"prefix").unwrap();
        assert_eq!(
            failed.recv_timeout(Duration::from_secs(5)).unwrap(),
            "injected write failure"
        );
        assert_eq!(bytes.recv_timeout(Duration::from_secs(5)).unwrap(), b"pr");
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(bytes.try_recv().is_err());
    }

    #[test]
    fn full_writer_queue_rejects_whole_messages() {
        struct BackpressuredWriter;
        impl Write for BackpressuredWriter {
            fn write(
                &mut self,
                _: &[u8],
            ) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        const CAPACITY: usize = 1024 * 1024 * 2;
        let mut writer = PtyWriter::spawn_with_capacity(BackpressuredWriter, CAPACITY).unwrap();
        let release = writer.reserve_write(1).unwrap();
        writer.write(&vec![0; CAPACITY - 2]).unwrap();
        assert_eq!(
            writer.write(b"ab").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.write(b"c").unwrap();
        writer.write_reserved(release, b"r", true).unwrap();
        writer.begin_deferred_write().unwrap();
        assert_eq!(
            writer.write(b"d").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.cancel_deferred_write();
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
        let result = Pty::spawn(
            1_u64,
            80,
            24,
            8,
            16,
            None,
            None,
            None,
            true,
            None,
            Arc::default(),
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

        let (_master, slave) = unix::open(pty_size(80, 24, 8, 16)).unwrap();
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
        let (_master, slave) = unix::open(pty_size(80, 24, 8, 16)).unwrap();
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
        let (_pty, _writer, _reader) = Pty::spawn(
            1_u64,
            80,
            24,
            8,
            16,
            None,
            None,
            Some(&environment),
            false,
            Some(dir.path().to_owned()),
            Arc::default(),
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
        let (_pty, _writer, _reader) = Pty::spawn_with_umask(
            1_u64,
            80,
            24,
            8,
            16,
            None,
            Some(argv),
            Some(&environment),
            false,
            None,
            Some(0o177),
            Arc::default(),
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
        let _session = Pty::spawn(
            42u64,
            80,
            24,
            8,
            16,
            None,
            Some(argv),
            Some(&environment),
            false,
            Some(cwd.path().to_owned()),
            Arc::default(),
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
        let (_pty, _writer, _reader) = Pty::spawn_command(
            42u64,
            80,
            24,
            8,
            16,
            None,
            Some(LaunchCommand::Cmd(
                r#"".\copy file.cmd" "source file.txt""#.into(),
            )),
            None,
            true,
            Some(dir.path().to_owned()),
            None,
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
        let (_pty, mut writer, mut reader) = Pty::spawn(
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
            } = PlatformMaster::spawn(pty_size(80, 24, 8, 16), builder).unwrap();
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
        let session = Pty::spawn(
            42u64,
            80,
            24,
            8,
            16,
            None,
            Some(command),
            Some(&environment),
            false,
            None,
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
        let deadline = Instant::now() + EXIT_DRAIN_TIMEOUT;
        let mut output = Vec::new();
        let mut buf = [0; 4096];
        let marker = b"descendant-output-after-parent-exit";
        while Instant::now() < deadline {
            reader.clear_pending();
            let read = reader.read(&mut buf);
            output.extend_from_slice(&buf[..read]);
            if output.windows(marker.len()).any(|bytes| bytes == marker)
                || (read == 0 && reader.output_ended())
            {
                break;
            }
            if read == 0 {
                thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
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
        } = PlatformMaster::spawn(pty_size(80, 24, 8, 16), command).unwrap();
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
            .enqueue(
                &vec![b'x'; 4 * 1024 * 1024],
                false,
                Some(Box::new(move || {
                    let _ = attempt.try_send(());
                    true
                })),
                None,
                None,
            )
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
            pty.resize(81, 24, 8, 16).unwrap();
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
            } = PlatformMaster::spawn(pty_size(80, 24, 8, 16), command).unwrap();
            let child = ChildGuard {
                child: process,
                reaped: false,
            };
            thread::sleep(Duration::from_millis(100));
            drop(child);
            finished.send(()).unwrap();
            drop((console, output, input));
        });
        done.recv_timeout(TEST_TIMEOUT).unwrap();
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
            let (pty, writer, mut reader) = Pty::spawn(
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

    #[test]
    fn closing_a_full_pump_drains_its_staged_chunk() {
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

        let (started_tx, started_rx) = mpsc::channel();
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
                Box::new(ObservedReads(started_tx)),
                Arc::new(OnceLock::from(consumer.clone())),
                pump_pending_read,
                pump_stop,
                &pump_output,
                || {},
            );
            consumer.unpark();
            done_tx.send(()).unwrap();
        });
        let mut reader = PtyReader {
            output,
            child_exited_at: Arc::default(),
            pump_thread: pump.thread().clone(),
            #[cfg(windows)]
            pump: None,
            stop_pump,
            pending_read,
            exit_drain: ExitDrain::default(),
            disable_input: None,
            close_legacy_console: None,
            cancel_native_read: None,
            #[cfg(unix)]
            cancel_poll: None,
        };

        // The read after the queue fills has one more chunk to write.
        for _ in 0..=MAX_BUFFER / MAX_READ_CHUNK {
            started_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        }
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !matches!(reader.output.lock().state, PumpOutput::Staged(_)) {
            assert!(Instant::now() < deadline, "pump did not stage its read");
            thread::yield_now();
        }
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

        let (pty, _writer, _reader) = Pty::spawn(
            0u64,
            80,
            24,
            8,
            16,
            None,
            Some(["/bin/sh", "-c", "read -r line"].map(OsString::from).into()),
            None,
            false,
            None,
            Arc::new(OnceLock::new()),
            |_, _| {},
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

    #[test]
    fn a_failed_native_resize_leaves_the_size_eligible_for_retry() {
        let mut last_sent = pty_size(80, 24, 8, 16);
        let requested = pty_size(81, 25, 8, 16);
        assert!(
            send_pty_size(&mut last_sent, requested, |_| Err(io::Error::other("busy"))).is_err()
        );
        assert_eq!(last_sent, pty_size(80, 24, 8, 16));
        send_pty_size(&mut last_sent, requested, |size| {
            assert_eq!(size, requested);
            Ok(())
        })
        .unwrap();
        assert_eq!(last_sent, requested);
        send_pty_size(&mut last_sent, requested, |_| panic!("size already sent")).unwrap();
    }
}

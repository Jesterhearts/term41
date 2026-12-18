//! Bounded PTY output, pump wakeups, and exit draining.

use std::io;
use std::io::Read;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
#[cfg(test)]
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;

use crate::ConsumerWake;
use crate::runtime;
#[cfg(windows)]
use crate::windows;

/// Maximum number of bytes read from the PTY in one pump iteration.
pub const MAX_READ_CHUNK: usize = 64 * 1024;
// Keep PTY read-ahead modest so interactive control input (Ctrl+C, etc.)
// doesn't end up visually stuck behind tens of megabytes of already-buffered
// output during huge bursts like `cat bigfile`.
/// Maximum bytes in the ring between the PTY reader and terminal task.
pub const MAX_BUFFER: usize = MAX_READ_CHUNK * 2; // 128 KB

pub(super) const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const EXIT_DRAIN_LIMIT: Duration = Duration::from_secs(30);
pub(super) const LEGACY_CLOSE_GRACE: Duration = Duration::from_secs(2);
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
    pub(super) pump: Option<(thread::JoinHandle<()>, bool)>,
    #[cfg(all(test, unix))]
    pub(super) pump: Option<tokio::task::JoinHandle<()>>,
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
    pub(super) fn spawn(
        runtime: &'static tokio::runtime::Runtime,
        start_time: Instant,
        #[cfg(unix)] reader: AsyncFd<std::fs::File>,
        #[cfg(windows)] reader: windows::Output,
        #[cfg(unix)] discard: Arc<Notify>,
        #[cfg(windows)] legacy_console: Option<windows::CloseConsole>,
        data_thread: ConsumerWake,
        child_exited_at: Arc<OnceLock<Instant>>,
        disable_input: impl FnOnce() + Clone + Send + Sync + 'static,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        let cancel_output = reader.stop_handle();
        #[cfg(all(test, windows))]
        let console_released = legacy_console.is_none();
        #[cfg(windows)]
        let legacy_pump_console = legacy_console.clone();
        let output = Arc::new(parking_lot::Mutex::new(OutputBuffer::default()));
        let pending_read = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_pending_read = pending_read.clone();
        let pump_stop = stop_pump.clone();
        let pump_output = output.clone();
        let disable_pump_input = disable_input.clone();
        let pump_exited_at = child_exited_at.clone();
        let pump_wake = Arc::new(Notify::new());
        let space = pump_wake.clone();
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
            .map_err(crate::child_started_error)?;
        #[cfg(not(test))]
        drop(pump);
        Ok(Self {
            pump_wake: ConsumerWake::Task(pump_wake),
            #[cfg(all(test, windows))]
            pump: Some((pump, console_released)),
            #[cfg(all(test, unix))]
            pump: Some(pump),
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
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn with_ended_output(
        bytes: &[u8],
        end: PtyOutputEnd,
    ) -> Self {
        assert!(bytes.len() <= MAX_BUFFER);
        Self {
            pump_wake: Default::default(),
            #[cfg(test)]
            pump: None,
            stop_pump: Arc::default(),
            pending_read: Arc::default(),
            output: Arc::new(parking_lot::Mutex::new(OutputBuffer {
                bytes: bytes.iter().copied().collect(),
                state: PumpOutput::Ended(end),
                consumer_started: None,
            })),
            child_exited_at: Arc::default(),
            exit_drain: Default::default(),
            disable_input: None,
            close_legacy_console: None,
            cancel_native_read: None,
        }
    }

    #[cfg(all(test, windows))]
    pub(super) fn child_exited_at(&self) -> Option<Instant> {
        self.child_exited_at.get().copied()
    }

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
    use std::io::Write;
    use std::sync::mpsc;

    use super::*;
    use crate::PtyWriter;
    use crate::TEST_TIMEOUT;
    use crate::test_support::read_output_until;
    use crate::writer::tests::SendBytes;

    #[test]
    fn child_that_exits_during_startup_gets_a_full_drain_window() {
        let reader = PtyReader {
            pump_wake: Arc::new(OnceLock::from(thread::current())).into(),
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
}

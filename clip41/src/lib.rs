#![deny(unsafe_code)]

//! System clipboard access with a graceful in-memory fallback.
//!
//! Wraps [`arboard`] and, when initialization fails (headless systems, CI,
//! disabled Wayland protocols), falls back to a per-process buffer so
//! OSC 52 round-trips still behave sensibly without producing runtime errors.
//! Platform calls have a bounded wait. Text requests and native image reads
//! share a worker, while raw image helpers can run alongside text requests.

use std::sync::Arc;
use std::sync::Mutex;
#[cfg(feature = "system-clipboard")]
use std::sync::OnceLock;
#[cfg(feature = "system-clipboard")]
use std::sync::mpsc;
use std::task::Poll;

#[cfg(feature = "system-clipboard")]
use arboard::Clipboard as ArboardClipboard;
use utils41::Instant;

#[cfg(feature = "system-clipboard")]
mod worker;
#[cfg(feature = "system-clipboard")]
mod worker_process;

#[cfg(feature = "system-clipboard")]
pub use worker_process::configure_platform_worker;

pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 128 * 1024 * 1024;
pub mod mime;
#[cfg(feature = "system-clipboard")]
pub use worker_process::run_platform_worker;

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
const RAW_CLIPBOARD_HELPER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Release clipboard ownership and stop the platform helpers with a bounded
/// wait.
#[cfg(feature = "system-clipboard")]
pub fn shutdown_platform_workers() {
    let deadline = utils41::Instant::now() + std::time::Duration::from_millis(300);
    #[cfg(target_os = "linux")]
    let raw_children = raw_children::close();
    #[cfg(not(target_os = "linux"))]
    let raw_children = Vec::new();
    worker_process::shutdown_platform_workers(raw_children, deadline);
}

#[macro_use]
extern crate log;

/// Which selection an OSC 52 or right-click-copy operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardKind {
    /// The ordinary system clipboard, usually pasted with Ctrl+V.
    Clipboard,
    /// The X11/Wayland primary selection, usually pasted with middle click.
    Primary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    /// No write failed. If any selections were requested, at least one
    /// system selection was updated.
    System,
    /// All requested selections were updated only in the local buffer.
    LocalOnly,
    /// At least one requested selection could not be written.
    Failed,
}

#[cfg(feature = "system-clipboard")]
impl WriteOutcome {
    fn combine(
        self,
        other: Self,
    ) -> Self {
        match (self, other) {
            (Self::Failed, _) | (_, Self::Failed) => Self::Failed,
            (Self::System, _) | (_, Self::System) => Self::System,
            (Self::LocalOnly, Self::LocalOnly) => Self::LocalOnly,
        }
    }
}

/// An ordered write that can be returned intact if the worker is busy.
pub struct ClipboardWrite {
    pub kinds: Vec<ClipboardKind>,
    pub text: String,
    pub completed: Option<Box<dyn FnOnce(WriteOutcome) + Send>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAdmissionError {
    Busy,
    Stopped,
    Expired,
}

impl std::fmt::Display for WriteAdmissionError {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "previous clipboard request is still running",
            Self::Stopped => "clipboard worker stopped",
            Self::Expired => "clipboard request timed out",
        })
    }
}

pub enum ClipboardRead<Text = String> {
    Ready(Text),
    Pending(PendingText),
}

/// Memory reads always finish inline.
#[cfg(not(feature = "system-clipboard"))]
#[derive(Debug)]
pub enum PendingText {}

#[cfg(not(feature = "system-clipboard"))]
impl PendingText {
    pub fn poll(&self) -> Poll<Option<String>> {
        match *self {}
    }

    pub fn deadline(&self) -> Instant {
        match *self {}
    }
}

#[cfg(feature = "system-clipboard")]
#[derive(Debug)]
pub struct PendingText {
    receiver: mpsc::Receiver<Result<String, arboard::Error>>,
    deadline: utils41::Instant,
}

#[cfg(feature = "system-clipboard")]
impl PendingText {
    pub fn poll(&self) -> Poll<Option<String>> {
        if utils41::Instant::now() >= self.deadline {
            return Poll::Ready(None);
        }
        match self.receiver.try_recv() {
            Ok(Ok(text)) => Poll::Ready(Some(text)),
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => Poll::Ready(None),
            Err(mpsc::TryRecvError::Empty) => Poll::Pending,
        }
    }

    pub fn deadline(&self) -> utils41::Instant {
        self.deadline
    }
}

/// Clipboard facade with a real system backend when available and an
/// in-memory fallback for headless or unsupported environments.
pub struct Clipboard {
    backend: Arc<Backend>,
}

/// With system support, share the process clipboard. Otherwise each default is
/// isolated.
impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

enum Backend {
    #[cfg(feature = "system-clipboard")]
    Real(worker::ClipboardWorker),
    InMemory(Mutex<Selections>),
}

#[cfg(feature = "system-clipboard")]
static CLIPBOARD: OnceLock<Arc<Backend>> = OnceLock::new();

/// Use the process-wide in-memory clipboard when the platform worker cannot
/// be configured. Call before opening any clipboard handles.
#[cfg(feature = "system-clipboard")]
pub fn configure_local_clipboard() {
    let _ = CLIPBOARD.set(Clipboard::in_memory().backend);
}

/// Latest deadline among active and queued clipboard writes, if any.
#[cfg(feature = "system-clipboard")]
pub fn pending_write_deadline() -> Option<utils41::Instant> {
    match CLIPBOARD.get()?.as_ref() {
        Backend::Real(worker) => worker.pending_write_deadline(),
        Backend::InMemory(_) => None,
    }
}

#[derive(Default)]
struct Selections {
    clipboard: Arc<String>,
    primary: Arc<String>,
    formats: [mime::Formats; 2],
}

impl Selections {
    fn set_text(
        &mut self,
        kind: ClipboardKind,
        text: Arc<String>,
    ) {
        self.formats[kind as usize].clear();
        *self.slot(kind) = text;
    }

    fn slot(
        &mut self,
        kind: ClipboardKind,
    ) -> &mut Arc<String> {
        match kind {
            ClipboardKind::Clipboard => &mut self.clipboard,
            ClipboardKind::Primary => &mut self.primary,
        }
    }
}

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
impl Clipboard {
    #[cfg(not(feature = "system-clipboard"))]
    /// Create a private selection store without a platform worker.
    pub fn new() -> Self {
        Self::in_memory()
    }

    #[cfg(not(feature = "system-clipboard"))]
    pub fn read_image(&mut self) -> Result<ClipboardImage, String> {
        Err("memory clipboard contains text only".into())
    }

    /// Open a handle to the process-wide clipboard.
    ///
    /// The platform worker is initialized on first use. When the platform
    /// clipboard is unavailable, requests share an in-memory clipboard.
    #[cfg(feature = "system-clipboard")]
    pub fn new() -> Self {
        let backend = CLIPBOARD.get_or_init(|| match worker::spawn() {
            Ok(worker) => Arc::new(Backend::Real(worker)),
            Err(e) => {
                warn!("clipboard unavailable, falling back to in-memory: {e}");
                Clipboard::in_memory().backend
            }
        });
        Self {
            backend: Arc::clone(backend),
        }
    }

    /// Create an isolated in-memory clipboard.
    ///
    /// Used by tests and by callers that need deterministic clipboard
    /// behavior without touching the OS.
    pub fn in_memory() -> Self {
        Self {
            backend: Arc::new(Backend::InMemory(Mutex::default())),
        }
    }

    /// Store UTF-8 text in the requested selection. Logs a warning when the
    /// backend fails, times out, or is still processing a timed-out request.
    pub fn set(
        &mut self,
        kind: ClipboardKind,
        text: &str,
    ) {
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(cb) => {
                let result = worker::set_text(cb, kind, text);
                if let Err(e) = result {
                    warn!("clipboard set failed: {e}");
                }
            }
            Backend::InMemory(selections) => {
                selections
                    .lock()
                    .unwrap()
                    .set_text(kind, Arc::new(text.to_owned()));
            }
        }
    }

    /// Read UTF-8 text from the requested selection.
    ///
    /// Returns `None` when the platform clipboard reports an error, times out,
    /// or is still processing a timed-out request. The in-memory fallback
    /// always returns the stored string, possibly empty.
    pub fn get(
        &mut self,
        kind: ClipboardKind,
    ) -> Option<String> {
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(cb) => match worker::get_text(cb, kind) {
                Ok(text) => Some(text),
                Err(e) => {
                    warn!("clipboard get failed: {e}");
                    None
                }
            },
            Backend::InMemory(selections) => {
                let text = selections.lock().unwrap().slot(kind).clone();
                Some(text.as_ref().clone())
            }
        }
    }

    /// Begin reading without waiting for the platform. A real backend wakes
    /// the calling thread when the result is ready.
    pub fn begin_read(
        &mut self,
        kind: ClipboardKind,
    ) -> Option<ClipboardRead> {
        #[cfg(feature = "system-clipboard")]
        let thread = Some(std::thread::current());
        #[cfg(not(feature = "system-clipboard"))]
        let thread = None;
        self.begin_read_waking(kind, thread)
    }

    /// Begin reading and wake the given thread when the platform replies.
    /// One read can wait behind an in-progress write without being overtaken
    /// by a later write.
    pub fn begin_read_waking(
        &mut self,
        kind: ClipboardKind,
        wake: Option<std::thread::Thread>,
    ) -> Option<ClipboardRead> {
        self.begin_read_with_wake(kind, wake.map(|thread| move || thread.unpark()))
    }

    /// Begin an ordered read and call `wake` on the clipboard worker once its
    /// pending result is available. Inline and rejected reads do not call it.
    pub fn begin_read_with_wake(
        &mut self,
        kind: ClipboardKind,
        wake: Option<impl FnOnce() + Send + 'static>,
    ) -> Option<ClipboardRead> {
        match self.begin_shared_read_with_wake(kind, wake)? {
            ClipboardRead::Ready(text) => Some(ClipboardRead::Ready(text.as_ref().clone())),
            ClipboardRead::Pending(text) => Some(ClipboardRead::Pending(text)),
        }
    }

    /// Like `begin_read_with_wake`, but shares an immutable snapshot of an
    /// inline result so callers can take it without copying the clipboard.
    pub fn begin_shared_read_with_wake(
        &mut self,
        kind: ClipboardKind,
        wake: Option<impl FnOnce() + Send + 'static>,
    ) -> Option<ClipboardRead<Arc<String>>> {
        self.begin_shared_read_before(kind, wake, Instant::now() + REQUEST_TIMEOUT)
    }

    /// Begin a read with a deadline that includes time already spent waiting
    /// in the caller's queue.
    pub fn begin_shared_read_before(
        &mut self,
        kind: ClipboardKind,
        wake: Option<impl FnOnce() + Send + 'static>,
        deadline: Instant,
    ) -> Option<ClipboardRead<Arc<String>>> {
        #[cfg(not(feature = "system-clipboard"))]
        let _ = wake;
        if Instant::now() >= deadline {
            return None;
        }
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => {
                let wake = wake.map(|wake| Box::new(wake) as worker::ReadWake);
                let receiver =
                    worker::begin_get_text_before(worker, kind, wake, true, deadline).ok()?;
                Some(ClipboardRead::Pending(PendingText { receiver, deadline }))
            }
            Backend::InMemory(selections) => {
                let text = selections.lock().unwrap().slot(kind).clone();
                Some(ClipboardRead::Ready(text))
            }
        }
    }

    /// Request text without waiting for the platform. The callback runs once
    /// with the result, on the worker thread or inline for the in-memory
    /// backend. Blocking calls to the shared clipboard worker fail immediately
    /// from its callbacks. The worker continues if a callback panics on it.
    /// A busy or closed worker returns `false` without calling the callback.
    pub fn read_text_async(
        &mut self,
        kind: ClipboardKind,
        callback: impl FnOnce(Option<String>) + Send + 'static,
    ) -> bool {
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => worker::read_text_async(worker, kind, Box::new(callback)),
            Backend::InMemory(selections) => {
                let text = selections.lock().unwrap().slot(kind).clone();
                callback(Some(text.as_ref().clone()));
                true
            }
        }
    }

    /// Start an ordered write without waiting. Returns whether the worker
    /// accepted the request, the in-memory selections were updated, or no
    /// selections were requested.
    pub fn begin_write(
        &mut self,
        kinds: Vec<ClipboardKind>,
        text: String,
    ) -> bool {
        self.write_text_async(kinds, text, |_| {})
    }

    /// Copy the newest mouse selection, merging copies while the worker is
    /// busy.
    pub fn set_primary_selection(
        &mut self,
        text: String,
    ) {
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => {
                if let Err(error) = worker::set_primary_selection(worker, text) {
                    warn!("could not copy primary selection: {error}");
                }
            }
            Backend::InMemory(selections) => {
                selections
                    .lock()
                    .unwrap()
                    .set_text(ClipboardKind::Primary, Arc::new(text));
            }
        }
    }

    /// Run the callback when the accepted write completes, on the worker
    /// thread or inline for the in-memory backend. Blocking calls to the
    /// shared clipboard worker fail immediately from its callbacks. The
    /// worker continues if a callback panics on it.
    /// An empty selection list is a successful no-op: it returns `true` and
    /// calls the callback inline with [`WriteOutcome::System`]. Rejected
    /// requests do not call the callback.
    pub fn write_text_async(
        &mut self,
        kinds: Vec<ClipboardKind>,
        text: String,
        callback: impl FnOnce(WriteOutcome) + Send + 'static,
    ) -> bool {
        let write = ClipboardWrite {
            kinds,
            text,
            completed: Some(Box::new(callback)),
        };
        if let Err((error, _)) = self.try_write_text_before(write, Instant::now() + REQUEST_TIMEOUT)
        {
            warn!("clipboard set failed: {error}");
            return false;
        }
        true
    }

    /// Try to submit a write without blocking. On rejection, return the
    /// original text and callback without invoking it. A retry should use the
    /// same deadline, which also limits the platform write.
    pub fn try_write_text_before(
        &mut self,
        write: ClipboardWrite,
        deadline: Instant,
    ) -> Result<(), (WriteAdmissionError, ClipboardWrite)> {
        if Instant::now() >= deadline {
            return Err((WriteAdmissionError::Expired, write));
        }
        if write.kinds.is_empty() {
            if let Some(completed) = write.completed {
                completed(WriteOutcome::System);
            }
            return Ok(());
        }
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => worker::try_set_selections_before(worker, write, deadline),
            Backend::InMemory(selections) => {
                {
                    let mut selections = selections.lock().unwrap();
                    let text = Arc::new(write.text);
                    for kind in write.kinds {
                        selections.set_text(kind, text.clone());
                    }
                }
                if let Some(completed) = write.completed {
                    completed(WriteOutcome::LocalOnly);
                }
                Ok(())
            }
        }
    }

    /// Read the system clipboard as raw RGBA pixel data. Returns `None`
    /// when the clipboard doesn't hold an image (the common case - most
    /// pastes are text), the in-memory test fallback is in use, or the
    /// platform backend reports an error. Errors get a `debug!` log
    /// rather than `warn!` because "no image on the clipboard" lands here
    /// too, and that's the expected path for a regular paste.
    pub fn get_image(&mut self) -> Option<ClipboardImage> {
        self.read_image()
            .inspect_err(|e| debug!("clipboard image not available: {e}"))
            .ok()
    }

    /// Read the image, retaining the platform or size error for callers that
    /// need to explain why the operation failed. The 128 MiB limit applies to
    /// returned RGBA pixels. Arboard cannot inspect image dimensions before
    /// native conversion. The configured Linux and Windows helpers limit their
    /// own memory use during conversion.
    #[cfg(feature = "system-clipboard")]
    pub fn read_image(&mut self) -> Result<ClipboardImage, String> {
        let Backend::Real(cb) = self.backend.as_ref() else {
            return Err("clipboard does not hold a supported image".to_owned());
        };
        worker::get_image(cb)
    }
}

/// Try to read raw encoded image bytes from the system clipboard,
/// preserving the original format (important for animated GIFs which
/// `arboard` decodes to a single RGBA frame, losing animation).
///
/// Tries `image/gif` first so animated content is preserved when
/// available, then falls back to `image/png`. Returns `None` when
/// neither format is on the clipboard or the platform tools aren't
/// installed.
///
/// On Linux this reserves a raw read while the clipboard worker is idle,
/// then runs `wl-paste` (Wayland) or `xclip` (X11) separately. Returns `None`
/// if either worker is busy or the platform is unsupported. The caller can
/// fall back to [`Clipboard::get_image`].
#[cfg(feature = "system-clipboard")]
pub fn get_raw_image_bytes() -> Option<Vec<u8>> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let clipboard = Clipboard::new();
        let Backend::Real(worker) = clipboard.backend.as_ref() else {
            return None;
        };
        worker::get_raw_image(worker)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    None
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
fn read_system_raw_image_bytes() -> Option<Vec<u8>> {
    let wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    let x11 = std::env::var_os("DISPLAY").is_some();
    read_raw_image_bytes(wayland, x11, |helper, args| {
        let mut command = std::process::Command::new(helper);
        command.args(args);
        command
    })
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
fn read_raw_image_bytes(
    wayland: bool,
    x11: bool,
    mut command: impl FnMut(&str, &[&str]) -> std::process::Command,
) -> Option<Vec<u8>> {
    const MIME_TYPES: [&str; 2] = ["image/gif", "image/png"];
    if wayland {
        let mut result = RawClipboardRead::NoData;
        for mime in MIME_TYPES {
            result = bounded_clipboard_output(&mut command(
                "wl-paste",
                &["--no-newline", "--type", mime],
            ));
            if result != RawClipboardRead::NoData {
                break;
            }
        }
        match result {
            RawClipboardRead::Bytes(bytes) => return Some(bytes),
            RawClipboardRead::NoData => return None,
            RawClipboardRead::Unavailable => {}
        }
    }
    if x11 {
        for mime in MIME_TYPES {
            if let RawClipboardRead::Bytes(bytes) = bounded_clipboard_output(&mut command(
                "xclip",
                &["-selection", "clipboard", "-t", mime, "-o"],
            )) {
                return Some(bytes);
            }
        }
    }
    None
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum RawClipboardRead {
    Bytes(Vec<u8>),
    NoData,
    Unavailable,
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
fn wayland_clipboard_declined(stderr: &[u8]) -> bool {
    stderr.split(|&byte| byte == b'\n').any(|line| {
        matches!(
            line,
            b"Nothing is copied" | b"No selection" | b"No suitable type of content copied"
        ) || line.starts_with(b"Clipboard content is not available as requested type ")
    })
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
fn bounded_clipboard_output(command: &mut std::process::Command) -> RawClipboardRead {
    use std::fs::File;
    use std::io::ErrorKind;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::time::Duration;

    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;
    use rustix::event::poll;
    use rustix::fs::OFlags;
    use rustix::fs::fcntl_getfl;
    use rustix::fs::fcntl_setfl;
    use utils41::Instant;

    const MAX_BYTES: usize = 64 * 1024 * 1024;
    const MAX_STDERR: usize = 8 * 1024;
    let deadline = Instant::now() + RAW_CLIPBOARD_HELPER_TIMEOUT;
    let Some((child, stdout, stderr)) = raw_children::spawn(command) else {
        return RawClipboardRead::Unavailable;
    };
    let result = (|| {
        let mut streams = [
            Some(File::from(OwnedFd::from(stdout))),
            Some(File::from(OwnedFd::from(stderr))),
        ];
        for stream in streams.iter().flatten() {
            fcntl_setfl(stream, fcntl_getfl(stream).ok()? | OFlags::NONBLOCK).ok()?;
        }
        let mut bytes = Vec::new();
        let mut diagnostic = Vec::new();
        let mut buf = [0; 16 * 1024];
        loop {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let timeout = Timespec {
                tv_sec: remaining.as_secs() as i64,
                tv_nsec: remaining.subsec_nanos().into(),
            };
            let ready = match &streams {
                [Some(stdout), Some(stderr)] => poll(
                    &mut [
                        PollFd::new(stdout, PollFlags::IN),
                        PollFd::new(stderr, PollFlags::IN),
                    ],
                    Some(&timeout),
                ),
                [Some(pipe), None] | [None, Some(pipe)] => {
                    poll(&mut [PollFd::new(pipe, PollFlags::IN)], Some(&timeout))
                }
                [None, None] => break,
            };
            match ready {
                Ok(0) => return None,
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => return None,
                Ok(_) => {}
            }
            for (index, stream) in streams.iter_mut().enumerate() {
                let Some(pipe) = stream.as_mut() else {
                    continue;
                };
                match pipe.read(&mut buf) {
                    Ok(0) => *stream = None,
                    Ok(len) if index == 1 => {
                        diagnostic
                            .extend_from_slice(&buf[..len.min(MAX_STDERR - diagnostic.len())]);
                    }
                    Ok(len) if len <= MAX_BYTES - bytes.len() => {
                        bytes.extend_from_slice(&buf[..len])
                    }
                    Ok(_) => return Some(RawClipboardRead::NoData),
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::Interrupted | ErrorKind::WouldBlock
                        ) => {}
                    Err(_) => return None,
                }
            }
        }
        while Instant::now() < deadline {
            if let Some(status) = child.lock().unwrap().as_mut()?.try_wait().ok()? {
                return if status.success() && !bytes.is_empty() {
                    Some(RawClipboardRead::Bytes(bytes))
                } else if status.success()
                    || (status.code() == Some(1) && wayland_clipboard_declined(&diagnostic))
                {
                    Some(RawClipboardRead::NoData)
                } else {
                    None
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    })();
    raw_children::reap(&child);
    result.unwrap_or(RawClipboardRead::Unavailable)
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
mod raw_children {
    use std::io;
    use std::process::Child;
    use std::process::ChildStderr;
    use std::process::ChildStdout;
    use std::process::Command;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::Mutex;

    use crate::worker_process::WorkerChildren;
    use crate::worker_process::kill_and_reap;

    type RawChild = Arc<Mutex<Option<Child>>>;
    static CHILDREN: WorkerChildren<Mutex<Option<Child>>> = WorkerChildren::new();

    pub(super) fn spawn(command: &mut Command) -> Option<(RawChild, ChildStdout, ChildStderr)> {
        start(&CHILDREN, command, Command::spawn)
    }

    fn start(
        registry: &WorkerChildren<Mutex<Option<Child>>>,
        command: &mut Command,
        spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> Option<(RawChild, ChildStdout, ChildStderr)> {
        if registry.is_closed() {
            return None;
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = spawn(command).ok()?;
        let stdout = child.stdout.take().expect("piped clipboard stdout");
        let stderr = child.stderr.take().expect("piped clipboard stderr");
        let child = Arc::new(Mutex::new(Some(child)));
        if !registry.register(&child) {
            reap(&child);
            return None;
        }
        Some((child, stdout, stderr))
    }

    pub(super) fn reap(child: &RawChild) {
        let child = child.lock().unwrap().take();
        if let Some(child) = child {
            kill_and_reap(child);
        }
    }

    pub(super) fn close() -> Vec<Child> {
        CHILDREN
            .close()
            .iter()
            .filter_map(|child| child.lock().unwrap().take())
            .collect()
    }

    #[test]
    fn shutdown_closes_the_registry_while_a_raw_helper_is_starting() {
        use std::sync::mpsc;
        use std::time::Duration;

        let registry = Arc::new(WorkerChildren::new());
        let (started, start_result) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let opener_registry = registry.clone();
        let opener = std::thread::spawn(move || {
            start(
                &opener_registry,
                Command::new("/bin/sleep").arg("30"),
                |command| {
                    let child = command.spawn()?;
                    started.send(child.id()).unwrap();
                    let _ = paused.recv();
                    Ok(child)
                },
            )
        });
        let pid = start_result.recv_timeout(Duration::from_secs(3)).unwrap();
        let (completed, done) = mpsc::channel();
        let shutdown = std::thread::spawn(move || completed.send(registry.close().is_empty()));
        let closed_before_spawn = done.recv_timeout(Duration::from_secs(1)) == Ok(true);
        resume.send(()).unwrap();
        let _ = shutdown.join().unwrap();
        assert!(opener.join().unwrap().is_none());
        assert!(closed_before_spawn);
        crate::worker_process::assert_child_reaped(pid);
    }
}

/// Owned RGBA pixel data from the system clipboard. `width * height * 4`
/// bytes, row-major, top-down - same layout as `DecodedImage` everywhere
/// else in the codebase, so the bytes can be re-encoded or passed
/// through to the renderer without conversion.
pub struct ClipboardImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Row-major RGBA8 pixels, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Clipboard {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let variant = match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(_) => "real",
            Backend::InMemory(_) => "in-memory",
        };
        f.debug_struct("Clipboard")
            .field("backend", &variant)
            .finish()
    }
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
fn set_real(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
    text: &str,
) -> Result<(), arboard::Error> {
    use arboard::LinuxClipboardKind;
    use arboard::SetExtLinux;
    let linux_kind = match kind {
        ClipboardKind::Clipboard => LinuxClipboardKind::Clipboard,
        ClipboardKind::Primary => LinuxClipboardKind::Primary,
    };
    cb.set().clipboard(linux_kind).text(text.to_owned())
}

#[cfg(feature = "system-clipboard")]
#[cfg(target_os = "linux")]
fn get_real(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<String, arboard::Error> {
    use arboard::GetExtLinux;
    use arboard::LinuxClipboardKind;
    let linux_kind = match kind {
        ClipboardKind::Clipboard => LinuxClipboardKind::Clipboard,
        ClipboardKind::Primary => LinuxClipboardKind::Primary,
    };
    cb.get().clipboard(linux_kind).text()
}

// Primary selection stays in the application worker on single-clipboard
// platforms.
#[cfg(feature = "system-clipboard")]
#[cfg(not(target_os = "linux"))]
fn set_real(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
    text: &str,
) -> Result<(), arboard::Error> {
    if kind == ClipboardKind::Primary {
        return Err(arboard::Error::ClipboardNotSupported);
    }
    cb.set_text(text.to_owned())
}

#[cfg(feature = "system-clipboard")]
#[cfg(not(target_os = "linux"))]
fn get_real(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<String, arboard::Error> {
    if kind == ClipboardKind::Primary {
        return Err(arboard::Error::ClipboardNotSupported);
    }
    cb.get_text()
}

#[cfg(feature = "system-clipboard")]
#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;

    use super::Clipboard;
    use super::ClipboardKind;

    #[test]
    fn local_clipboard_configuration_shares_text_without_a_platform_worker() {
        const CHILD: &str = "TERM41_TEST_LOCAL_CLIPBOARD";
        if std::env::var_os(CHILD).is_some() {
            super::configure_local_clipboard();
            let mut writer = Clipboard::new();
            let mut reader = Clipboard::new();
            writer.set(ClipboardKind::Clipboard, "local text");
            assert_eq!(
                reader.get(ClipboardKind::Clipboard).as_deref(),
                Some("local text")
            );
            assert!(super::get_raw_image_bytes().is_none());
            assert!(matches!(
                reader.backend.as_ref(),
                super::Backend::InMemory(_)
            ));
            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::local_clipboard_configuration_shares_text_without_a_platform_worker",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_clipboard_falls_back_to_x11_for_unavailable_wayland() {
        const GIF: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\x21\xf9\x04\0\x0a\0\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x21\xf9\x04\0\x0a\0\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x4c\x01\0\x3b";
        for wayland_failure in [
            None,
            Some("echo 'Failed to connect to a Wayland server' >&2; exit 1"),
        ] {
            let mut calls = Vec::new();
            let bytes = super::read_raw_image_bytes(true, true, |helper, args| {
                calls.push(helper.to_owned());
                match helper {
                    "wl-paste" => {
                        assert_eq!(args, ["--no-newline", "--type", "image/gif"]);
                        match wayland_failure {
                            Some(script) => shell_command(script),
                            None => Command::new("/dev/null/wl-paste"),
                        }
                    }
                    "xclip" => {
                        assert_eq!(args, ["-selection", "clipboard", "-t", "image/gif", "-o"]);
                        let octal: String =
                            GIF.iter().map(|byte| format!("\\{byte:03o}")).collect();
                        shell_command(&format!("printf '{octal}'"))
                    }
                    _ => unreachable!(),
                }
            });
            assert_eq!(bytes.as_deref(), Some(GIF));
            assert_eq!(calls, ["wl-paste", "xclip"]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_clipboard_does_not_use_x11_when_wayland_declines_a_format() {
        for (png_script, expected) in [
            ("printf wayland-png", Some(&b"wayland-png"[..])),
            ("echo 'Nothing is copied' >&2; exit 1", None),
        ] {
            let mut formats = Vec::new();
            let bytes = super::read_raw_image_bytes(true, true, |helper, args| {
                assert_eq!(helper, "wl-paste");
                formats.push(args[2].to_owned());
                match args {
                    ["--no-newline", "--type", "image/gif"] => shell_command(
                        "echo 'Clipboard content is not available as requested type \
                         \"image/gif\"' >&2; exit 1",
                    ),
                    ["--no-newline", "--type", "image/png"] => shell_command(png_script),
                    _ => unreachable!(),
                }
            });
            assert_eq!(bytes.as_deref(), expected);
            assert_eq!(formats, ["image/gif", "image/png"]);
        }
    }

    #[cfg(target_os = "linux")]
    fn shell_command(script: &str) -> std::process::Command {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clipboard_helper_timeout_kills_and_reaps_the_child() {
        use std::time::Duration;
        use std::time::SystemTime;

        use utils41::Instant;

        let stamp = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let pid_file =
            std::env::temp_dir().join(format!("clip41-timeout-{}-{stamp}", std::process::id()));
        std::fs::File::create_new(&pid_file).unwrap();
        let started = Instant::now();
        let result = super::bounded_clipboard_output(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    "printf '%s' \"$$\" > \"$1\"; exec sleep 30",
                    "clipboard-helper",
                ])
                .arg(&pid_file),
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        std::fs::remove_file(pid_file).unwrap();
        assert_eq!(result, super::RawClipboardRead::Unavailable);
        assert!(started.elapsed() >= Duration::from_secs(1));
        super::worker_process::assert_child_reaped(pid.parse().unwrap());
    }

    #[test]
    fn default_handles_share_one_backend() {
        let opener = std::thread::spawn(Clipboard::new);
        let mut first = Clipboard::default();
        let mut second = opener.join().unwrap();
        assert!(Arc::ptr_eq(&first.backend, &second.backend));

        if matches!(first.backend.as_ref(), super::Backend::InMemory(_)) {
            first.set(ClipboardKind::Clipboard, "copied in another tab");
            first.set(ClipboardKind::Primary, "selected in another window");
            drop(first);
            assert_eq!(
                second.get(ClipboardKind::Clipboard).as_deref(),
                Some("copied in another tab")
            );
            assert_eq!(
                second.get(ClipboardKind::Primary).as_deref(),
                Some("selected in another window")
            );
            let mut isolated = Clipboard::in_memory();
            assert_eq!(isolated.get(ClipboardKind::Clipboard).as_deref(), Some(""));
            assert_eq!(isolated.get(ClipboardKind::Primary).as_deref(), Some(""));
        }
    }

    #[test]
    fn async_reads_return_the_requested_in_memory_selection() {
        let mut clipboard = Clipboard::in_memory();
        assert!(clipboard.begin_write(vec![ClipboardKind::Primary], "selection".to_owned()));
        for (kind, expected) in [
            (ClipboardKind::Clipboard, ""),
            (ClipboardKind::Primary, "selection"),
        ] {
            let (send, receive) = std::sync::mpsc::channel();
            assert!(clipboard.read_text_async(kind, move |text| send.send(text).unwrap()));
            assert_eq!(receive.try_recv().unwrap().as_deref(), Some(expected));
        }
    }
}

#[test]
fn isolated_selections() {
    let mut a = Clipboard::in_memory();
    let mut b = Clipboard::in_memory();
    for kind in [ClipboardKind::Clipboard, ClipboardKind::Primary] {
        a.set(kind, "local");
        assert_eq!(a.get(kind).as_deref(), Some("local"));
        assert_eq!(b.get(kind).as_deref(), Some(""));
    }
}

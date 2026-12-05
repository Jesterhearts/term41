#![forbid(unsafe_code)]

//! System clipboard access with a graceful in-memory fallback.
//!
//! Wraps [`arboard`] and, when initialization fails (headless systems, CI,
//! disabled Wayland protocols), falls back to a per-process buffer so
//! OSC 52 round-trips still behave sensibly without producing runtime errors.
//! Platform calls run on a worker with a bounded wait. A stalled request
//! prevents further requests on that clipboard until it finishes, without
//! keeping the terminal locked for the platform's full timeout.

use std::sync::mpsc;
use std::task::Poll;

use arboard::Clipboard as ArboardClipboard;

mod worker;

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

pub enum ClipboardRead {
    Ready(String),
    Pending(PendingText),
}

#[derive(Debug)]
pub struct PendingText(mpsc::Receiver<Result<String, arboard::Error>>);

impl PendingText {
    pub fn poll(&self) -> Poll<Option<String>> {
        match self.0.try_recv() {
            Ok(Ok(text)) => Poll::Ready(Some(text)),
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => Poll::Ready(None),
            Err(mpsc::TryRecvError::Empty) => Poll::Pending,
        }
    }
}

/// Clipboard facade with a real system backend when available and an
/// in-memory fallback for headless or unsupported environments.
pub struct Clipboard {
    backend: Backend,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

enum Backend {
    Real(worker::ClipboardWorker),
    InMemory { clipboard: String, primary: String },
}

impl Clipboard {
    /// Create a clipboard backed by the platform clipboard when possible.
    ///
    /// If the platform backend cannot be initialized, this falls back to an
    /// in-memory clipboard and logs a warning.
    pub fn new() -> Self {
        let backend = match worker::spawn() {
            Ok(cb) => Backend::Real(cb),
            Err(e) => {
                warn!("clipboard unavailable, falling back to in-memory: {e}");
                Backend::InMemory {
                    clipboard: String::new(),
                    primary: String::new(),
                }
            }
        };
        Self { backend }
    }

    /// Create an isolated in-memory clipboard.
    ///
    /// Used by tests and by callers that need deterministic clipboard
    /// behavior without touching the OS.
    pub fn in_memory() -> Self {
        Self {
            backend: Backend::InMemory {
                clipboard: String::new(),
                primary: String::new(),
            },
        }
    }

    /// Store UTF-8 text in the requested selection. Logs a warning when the
    /// backend fails, times out, or is still processing a timed-out request.
    pub fn set(
        &mut self,
        kind: ClipboardKind,
        text: &str,
    ) {
        match &mut self.backend {
            Backend::Real(cb) => {
                let result = worker::set_text(cb, kind, text);
                if let Err(e) = result {
                    warn!("clipboard set failed: {e}");
                }
            }
            Backend::InMemory { clipboard, primary } => {
                let slot = match kind {
                    ClipboardKind::Clipboard => clipboard,
                    ClipboardKind::Primary => primary,
                };
                slot.clear();
                slot.push_str(text);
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
        match &mut self.backend {
            Backend::Real(cb) => match worker::get_text(cb, kind) {
                Ok(text) => Some(text),
                Err(e) => {
                    warn!("clipboard get failed: {e}");
                    None
                }
            },
            Backend::InMemory { clipboard, primary } => {
                let slot = match kind {
                    ClipboardKind::Clipboard => clipboard,
                    ClipboardKind::Primary => primary,
                };
                Some(slot.clone())
            }
        }
    }

    /// Begin reading without waiting for the platform. A real backend wakes
    /// the calling thread when the result is ready.
    pub fn begin_read(
        &mut self,
        kind: ClipboardKind,
    ) -> Option<ClipboardRead> {
        self.begin_read_waking(kind, Some(std::thread::current()))
    }

    /// Begin reading and wake the given thread when the platform replies.
    pub fn begin_read_waking(
        &mut self,
        kind: ClipboardKind,
        wake: Option<std::thread::Thread>,
    ) -> Option<ClipboardRead> {
        match &mut self.backend {
            Backend::Real(worker) => {
                let receiver = worker::begin_get_text(worker, kind, wake).ok()?;
                Some(ClipboardRead::Pending(PendingText(receiver)))
            }
            Backend::InMemory { clipboard, primary } => {
                let text = match kind {
                    ClipboardKind::Clipboard => clipboard,
                    ClipboardKind::Primary => primary,
                };
                Some(ClipboardRead::Ready(text.clone()))
            }
        }
    }

    /// Request text without waiting for the platform. The callback runs once
    /// with the result, possibly inline for the in-memory backend. A busy or
    /// closed worker returns `false` without calling it.
    pub fn read_text_async(
        &mut self,
        kind: ClipboardKind,
        callback: impl FnOnce(Option<String>) + Send + 'static,
    ) -> bool {
        match &mut self.backend {
            Backend::Real(worker) => worker::read_text_async(worker, kind, Box::new(callback)),
            Backend::InMemory { clipboard, primary } => {
                let text = match kind {
                    ClipboardKind::Clipboard => clipboard,
                    ClipboardKind::Primary => primary,
                };
                callback(Some(text.clone()));
                true
            }
        }
    }

    /// Start an ordered write without waiting. Returns whether the worker
    /// accepted the request, or the in-memory selections were updated.
    pub fn begin_write(
        &mut self,
        kinds: Vec<ClipboardKind>,
        text: String,
    ) -> bool {
        match &mut self.backend {
            Backend::Real(worker) => {
                if let Err(error) = worker::begin_set_selections(worker, kinds, text) {
                    warn!("clipboard set failed: {error}");
                    return false;
                }
            }
            Backend::InMemory { .. } => {
                for kind in kinds {
                    self.set(kind, &text);
                }
            }
        }
        true
    }

    /// Read the system clipboard as raw RGBA pixel data. Returns `None`
    /// when the clipboard doesn't hold an image (the common case — most
    /// pastes are text), the in-memory test fallback is in use, or the
    /// platform backend reports an error. Errors get a `debug!` log
    /// rather than `warn!` because "no image on the clipboard" lands here
    /// too, and that's the expected path for a regular paste.
    pub fn get_image(&mut self) -> Option<ClipboardImage> {
        let Backend::Real(cb) = &mut self.backend else {
            return None;
        };
        match worker::get_image(cb) {
            Ok(img) => Some(img),
            Err(e) => {
                debug!("clipboard image not available: {e}");
                None
            }
        }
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
/// On Linux this shells out to `wl-paste` (Wayland) or `xclip` (X11).
/// Other platforms return `None` — the caller should fall back to
/// `Clipboard::get_image()`.
pub fn get_raw_image_bytes() -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        for mime in &["image/gif", "image/png"] {
            if let Some(bytes) = raw_clipboard_bytes(mime) {
                return Some(bytes);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn raw_clipboard_bytes(mime: &str) -> Option<Vec<u8>> {
    use std::process::Command;
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Some(bytes) = bounded_clipboard_output(Command::new("wl-paste").args([
            "--no-newline",
            "--type",
            mime,
        ]))
    {
        return Some(bytes);
    }
    if std::env::var_os("DISPLAY").is_some()
        && let Some(bytes) = bounded_clipboard_output(Command::new("xclip").args([
            "-selection",
            "clipboard",
            "-t",
            mime,
            "-o",
        ]))
    {
        return Some(bytes);
    }
    None
}

#[cfg(target_os = "linux")]
fn bounded_clipboard_output(command: &mut std::process::Command) -> Option<Vec<u8>> {
    use std::io::ErrorKind;
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;
    use rustix::event::poll;
    use rustix::fs::OFlags;
    use rustix::fs::fcntl_getfl;
    use rustix::fs::fcntl_setfl;

    const MAX_BYTES: usize = 64 * 1024 * 1024;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let result = (|| {
        let mut stdout = child.stdout.take()?;
        fcntl_setfl(&stdout, fcntl_getfl(&stdout).ok()? | OFlags::NONBLOCK).ok()?;
        let mut bytes = Vec::new();
        let mut buf = [0; 16 * 1024];
        loop {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let timeout = Timespec {
                tv_sec: remaining.as_secs() as i64,
                tv_nsec: remaining.subsec_nanos().into(),
            };
            let mut fds = [PollFd::new(&stdout, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => return None,
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => return None,
                Ok(_) => {}
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(len) if len <= MAX_BYTES - bytes.len() => bytes.extend_from_slice(&buf[..len]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                _ => return None,
            }
        }
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().ok()? {
                return (status.success() && !bytes.is_empty()).then_some(bytes);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    })();
    if result.is_none() && matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Owned RGBA pixel data from the system clipboard. `width * height * 4`
/// bytes, row-major, top-down — same layout as `DecodedImage` everywhere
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
        let variant = match self.backend {
            Backend::Real(_) => "real",
            Backend::InMemory { .. } => "in-memory",
        };
        f.debug_struct("Clipboard")
            .field("backend", &variant)
            .finish()
    }
}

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

// On non-Linux targets arboard has only one clipboard; primary degrades to it.
#[cfg(not(target_os = "linux"))]
fn set_real(
    cb: &mut ArboardClipboard,
    _kind: ClipboardKind,
    text: &str,
) -> Result<(), arboard::Error> {
    cb.set_text(text.to_owned())
}

#[cfg(not(target_os = "linux"))]
fn get_real(
    cb: &mut ArboardClipboard,
    _kind: ClipboardKind,
) -> Result<String, arboard::Error> {
    cb.get_text()
}

#[cfg(test)]
mod tests {
    use super::Clipboard;
    use super::ClipboardKind;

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

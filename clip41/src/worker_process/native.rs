//! Execute native clipboard requests and serve them over the worker pipe.

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use arboard::Clipboard as ArboardClipboard;

#[cfg(any(target_os = "macos", windows))]
pub(crate) use super::formats::encoded_image;
pub(crate) use super::formats::native_formats;
pub(crate) use super::formats::native_image;
use super::formats::read_target;
use super::formats::write_target;
use super::wire::*;
use crate::ClipboardError;
use crate::ClipboardKind;
use crate::WORKER_ARG;
use crate::subprocess::close_clipboard_helpers;
use crate::subprocess::stop_children;

#[cfg(any(target_os = "linux", windows))]
const NATIVE_WORKER_MEMORY_LIMIT: usize = 768 * 1024 * 1024;

pub(crate) fn open_native() -> Result<ArboardClipboard, ClipboardError> {
    // Arboard's Wayland backend can take ownership of the inherited socket
    // and remove WAYLAND_SOCKET. A configured worker uses WAYLAND_DISPLAY.
    #[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
    {
        let display = crate::linux::DisplayEnv::current();
        if display.has_mime_wayland() && display.has_inherited_wayland_socket() {
            return Err(ClipboardError::NotSupported);
        }
    }
    ArboardClipboard::new().map_err(arboard_error)
}

pub(crate) fn native_get(
    clipboard: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<String, ClipboardError> {
    read_target(clipboard, kind)?.text().map_err(arboard_error)
}

pub(crate) fn native_set(
    clipboard: &mut ArboardClipboard,
    kind: ClipboardKind,
    text: &str,
) -> Result<(), ClipboardError> {
    write_target(clipboard, kind)?
        .text(text)
        .map_err(arboard_error)
}

pub(super) fn arboard_error(error: arboard::Error) -> ClipboardError {
    match error {
        arboard::Error::ContentNotAvailable => ClipboardError::ContentNotAvailable,
        arboard::Error::ClipboardOccupied => ClipboardError::Occupied,
        arboard::Error::ClipboardNotSupported => ClipboardError::NotSupported,
        arboard::Error::ConversionFailure => ClipboardError::ConversionFailed,
        arboard::Error::Unknown { description } => ClipboardError::BackendFailed(description),
        error => ClipboardError::backend(error),
    }
}

/// Return `Some` only for the process invocation owned by the clipboard broker.
pub fn run_platform_worker(args: &[OsString]) -> Option<ExitCode> {
    if !matches!(args, [arg] if arg == WORKER_ARG) {
        return None;
    }
    #[cfg(target_os = "linux")]
    if let Err(error) = bound_native_clipboard_memory() {
        eprintln!("could not set the clipboard worker memory limit: {error}");
        return Some(ExitCode::FAILURE);
    }
    Some(run_worker())
}

#[cfg(target_os = "linux")]
fn bound_native_clipboard_memory() -> rustix::io::Result<()> {
    use rustix::process::Resource;
    use rustix::process::getrlimit;
    use rustix::process::setrlimit;

    // Native decoding can allocate before arboard hands back an image. Allow
    // room for the conversion, the bounded reply and the process itself.
    let mut limit = getrlimit(Resource::As);
    let ceiling = NATIVE_WORKER_MEMORY_LIMIT as u64;
    limit.current = Some(
        limit
            .current
            .map_or(ceiling, |existing| existing.min(ceiling)),
    );
    limit.maximum = Some(
        limit
            .maximum
            .map_or(ceiling, |existing| existing.min(ceiling)),
    );
    setrlimit(Resource::As, limit)
}

pub(super) struct OwnerRequests {
    requests: mpsc::Receiver<Vec<u8>>,
    initialized: Arc<AtomicBool>,
}

pub(super) enum OwnerRequest {
    Execute(Vec<u8>),
    Shutdown,
}

impl OwnerRequests {
    pub(super) fn start() -> io::Result<Self> {
        // Keep observing the owner pipe while a native clipboard call blocks.
        // There is at most one request per exchange.
        let (send, requests) = mpsc::sync_channel(1);
        let initialized = Arc::new(AtomicBool::new(false));
        let owner_initialized = initialized.clone();
        std::thread::Builder::new()
            .name("clipboard-owner".into())
            .spawn(move || {
                let mut input = io::stdin().lock();
                while let Ok(request) = read_frame(&mut input) {
                    if send.try_send(request).is_err() {
                        exit_for_owner(1);
                    }
                }
                exit_for_owner(i32::from(!owner_initialized.load(Ordering::Acquire)));
            })?;
        Ok(Self {
            requests,
            initialized,
        })
    }

    pub(super) fn mark_initialized(&self) {
        self.initialized.store(true, Ordering::Release);
    }

    pub(super) fn receive(&self) -> Option<OwnerRequest> {
        let request = self.requests.recv().ok()?;
        if request == [SHUTDOWN] {
            return Some(OwnerRequest::Shutdown);
        }
        Some(OwnerRequest::Execute(request))
    }
}

fn run_worker() -> ExitCode {
    #[cfg(windows)]
    let memory_job = utils41::worker_process::assign_current_process_to_job(
        utils41::worker_process::WindowsJobLimits {
            kill_on_close: false,
            process_memory_limit: Some(NATIVE_WORKER_MEMORY_LIMIT),
        },
    );
    let Ok(owner) = OwnerRequests::start() else {
        return ExitCode::FAILURE;
    };
    let mut clipboard = match open_native() {
        Ok(clipboard) => clipboard,
        Err(error) => {
            eprintln!("could not initialize the clipboard backend: {error}");
            return ExitCode::FAILURE;
        }
    };
    owner.mark_initialized();
    let mut output = io::stdout().lock();
    while let Some(request) = owner.receive() {
        let OwnerRequest::Execute(request) = request else {
            #[cfg(target_os = "linux")]
            if let Err(error) = super::formats::shutdown_extended() {
                let _ = write_reply(&mut output, &error_reply(error));
                return ExitCode::FAILURE;
            }
            // Arboard hands clipboard contents to the X11 clipboard manager
            // when its last handle is dropped.
            drop(clipboard);
            let _ = write_frame(&mut output, &[OK]);
            return ExitCode::SUCCESS;
        };
        #[cfg(windows)]
        if (request == [READ_IMAGE] || request == [READ_ENCODED_IMAGE])
            && let Err(error) = &memory_job
        {
            let response = error_reply(ClipboardError::backend(format!(
                "Could not limit clipboard image decoding: {error}"
            )));
            if write_reply(&mut output, &response).is_err() {
                break;
            }
            continue;
        }
        let response = run_request(&mut clipboard, &request).unwrap_or_else(error_reply);
        if write_reply(&mut output, &response).is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn exit_for_owner(code: i32) -> ! {
    // The native call can still be blocked on a helper when its owner exits.
    let deadline = Instant::now() + Duration::from_millis(25);
    stop_children(Vec::new(), close_clipboard_helpers(), deadline);
    std::process::exit(code);
}

fn run_request(
    clipboard: &mut ArboardClipboard,
    request: &[u8],
) -> Result<WorkerReply, ClipboardError> {
    let response = match request {
        [PING] => WorkerReply::status(OK),
        [FORMATS, selection, action, body @ ..] => {
            let operation = decode_operation(*action, body)?;
            let parts = native_formats(clipboard, decode_selection(*selection), operation)?;
            let mut payload = Vec::new();
            encode(&parts, &mut payload);
            WorkerReply::with_payload(OK, payload)
        }
        [READ_TEXT, selection] => {
            let text = native_get(clipboard, decode_selection(*selection))?;
            if text.len() > TEXT_FRAME_LIMIT - 1 {
                return Err(ClipboardError::ConversionFailed);
            }
            WorkerReply::with_payload(OK, text.into_bytes())
        }
        [WRITE_TEXT, selection, text @ ..] => {
            if text.len() > TEXT_FRAME_LIMIT - 2 {
                return Err(ClipboardError::ConversionFailed);
            }
            let text = std::str::from_utf8(text).map_err(ClipboardError::backend)?;
            native_set(clipboard, decode_selection(*selection), text)?;
            WorkerReply::status(OK)
        }
        #[cfg(any(target_os = "macos", windows))]
        [READ_ENCODED_IMAGE] => WorkerReply::with_payload(OK, encoded_image()?),
        [READ_IMAGE] => {
            let image = native_image(clipboard, ClipboardKind::Clipboard)?;
            if image.bytes.len() > crate::MAX_CLIPBOARD_IMAGE_BYTES {
                return Ok(WorkerReply::status(IMAGE_TOO_LARGE));
            }
            let width = u32::try_from(image.width).map_err(ClipboardError::backend)?;
            let height = u32::try_from(image.height).map_err(ClipboardError::backend)?;
            WorkerReply {
                status: OK,
                dimensions: Some((width, height)),
                payload: image.bytes,
            }
        }
        _ => return Err(ClipboardError::backend("Unknown clipboard request")),
    };
    Ok(response)
}

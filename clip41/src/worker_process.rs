use std::borrow::Cow;
use std::ffi::OsString;
use std::io::Read;
use std::io::Write;
use std::io::{
    self,
};
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use arboard::Clipboard as ArboardClipboard;
use arboard::Error;

use crate::ClipboardImage;
use crate::ClipboardKind;
use crate::mime::Formats;
use crate::mime::Operation;
use crate::mime::{
    self,
};
use crate::subprocess::ChildScope;
use crate::subprocess::WorkerChildren;
use crate::subprocess::close_clipboard_helpers;
use crate::subprocess::kill_and_reap;
use crate::subprocess::prepare_platform_worker;
use crate::subprocess::stop_children;
mod formats;
pub(super) use formats::native_formats;
pub(super) use formats::native_get;
pub(super) use formats::native_image;
pub(super) use formats::native_set;

#[cfg(windows)]
mod windows;

#[cfg(any(target_os = "linux", windows))]
const NATIVE_WORKER_MEMORY_LIMIT: usize = 768 * 1024 * 1024;

const WORKER_ARG: &str = "--internal-clipboard-worker";
const TEXT_FRAME_LIMIT: usize = mime::MAX_BYTES + 2;
const IMAGE_REPLY_HEADER_BYTES: usize = 1 + 2 * size_of::<u32>();
const FRAME_LIMIT: usize = crate::MAX_CLIPBOARD_IMAGE_BYTES + IMAGE_REPLY_HEADER_BYTES;
const PING: u8 = 0;
const READ_TEXT: u8 = 1;
const WRITE_TEXT: u8 = 2;
const READ_IMAGE: u8 = 3;
const SHUTDOWN: u8 = 4;
const FORMATS: u8 = 5;
#[cfg(any(target_os = "macos", windows))]
const READ_ENCODED_IMAGE: u8 = 6;
#[cfg(any(target_os = "macos", windows))]
pub(super) use formats::encoded_image;
const OK: u8 = 0;
const UNAVAILABLE: u8 = 1;
const BACKEND_FAILED: u8 = 2;
const IMAGE_TOO_LARGE: u8 = 3;
const OCCUPIED: u8 = 4;
const CONVERSION_FAILED: u8 = 5;
const UNSUPPORTED: u8 = 6;
static WORKER: OnceLock<PathBuf> = OnceLock::new();
static CHILDREN: WorkerChildren<WorkerChild> = WorkerChildren::new();

struct WorkerChild {
    child: Mutex<Option<Child>>,
    exchanges: mpsc::SyncSender<Exchange>,
}

pub(super) fn shutdown_platform_workers(deadline: Instant) {
    shutdown_children(&CHILDREN, close_clipboard_helpers(), deadline);
}

fn shutdown_children(
    registry: &WorkerChildren<WorkerChild>,
    raw_children: Vec<Child>,
    deadline: Instant,
) {
    let mut platform_children = Vec::new();
    for worker in registry.close() {
        let child = worker.child.lock().unwrap().take();
        let Some(child) = child else { continue };
        let (reply, _) = mpsc::sync_channel(1);
        let _ = worker.exchanges.try_send((vec![SHUTDOWN], reply, deadline));
        platform_children.push(child);
    }
    stop_children(platform_children, raw_children, deadline);
}

fn stop_child(child: &WorkerChild) {
    let child = child.child.lock().unwrap().take();
    if let Some(child) = child {
        kill_and_reap(child, ChildScope::PlatformWorker);
    }
}

/// Use a subprocess of the application to enforce clipboard deadlines.
/// The executable must dispatch its internal worker invocation to
/// [`run_platform_worker`] before it opens a GUI or uses the clipboard.
pub fn configure_platform_worker(executable: PathBuf) {
    let _ = WORKER.set(executable);
}

pub(crate) fn worker_executable() -> Option<&'static Path> {
    WORKER.get().map(PathBuf::as_path)
}

type Exchange = (
    Vec<u8>,
    mpsc::SyncSender<io::Result<ReplyFrame<Vec<u8>>>>,
    Instant,
);

struct ReplyFrame<Payload> {
    status: u8,
    dimensions: Option<(u32, u32)>,
    payload: Payload,
}

type WorkerReply = ReplyFrame<Cow<'static, [u8]>>;

impl WorkerReply {
    fn status(status: u8) -> Self {
        Self {
            status,
            dimensions: None,
            payload: Cow::Borrowed(&[]),
        }
    }

    fn with_payload(
        status: u8,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            payload: Cow::Owned(payload),
            ..Self::status(status)
        }
    }
}

pub(crate) struct ProcessClipboard {
    child: Arc<WorkerChild>,
    failed: bool,
}

impl ProcessClipboard {
    pub(crate) fn open(
        executable: &Path,
        deadline: Instant,
    ) -> Result<Self, Error> {
        Self::open_command(Command::new(executable).arg(WORKER_ARG), deadline)
    }

    fn open_command(
        command: &mut Command,
        deadline: Instant,
    ) -> Result<Self, Error> {
        Self::start(&CHILDREN, command, Command::spawn, deadline)
    }

    fn start(
        registry: &WorkerChildren<WorkerChild>,
        command: &mut Command,
        spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
        deadline: Instant,
    ) -> Result<Self, Error> {
        if registry.is_closed() {
            return Err(platform_error("Clipboard worker is shutting down"));
        }
        check_deadline(deadline)?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

            command.creation_flags(CREATE_NO_WINDOW);
        }
        prepare_platform_worker(command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = spawn(command).map_err(platform_error)?;
        let input = child.stdin.take().expect("piped clipboard worker input");
        let output = child.stdout.take().expect("piped clipboard worker output");
        let (exchanges, requests) = mpsc::sync_channel(1);
        let child = Arc::new(WorkerChild {
            child: Mutex::new(Some(child)),
            exchanges,
        });
        let mut clipboard = Self {
            child,
            failed: false,
        };
        if !registry.register(&clipboard.child) {
            return Err(platform_error("Clipboard worker is shutting down"));
        }
        std::thread::Builder::new()
            .name("clipboard-transport".into())
            .spawn(move || run_transport(input, output, requests))
            .map_err(platform_error)?;
        clipboard.exchange_before(vec![PING], deadline)?;
        Ok(clipboard)
    }

    pub(crate) fn get(
        &mut self,
        kind: ClipboardKind,
        deadline: Instant,
    ) -> Result<String, Error> {
        let frame = self.exchange_before(vec![READ_TEXT, encode_selection(kind)], deadline)?;
        String::from_utf8(frame.payload).map_err(platform_error)
    }

    pub(crate) fn set(
        &mut self,
        kind: ClipboardKind,
        text: &str,
        deadline: Instant,
    ) -> Result<(), Error> {
        if text.len() > TEXT_FRAME_LIMIT - 2 {
            return Err(platform_error("Clipboard text is too large"));
        }
        let mut request = Vec::with_capacity(2 + text.len());
        request.extend([WRITE_TEXT, encode_selection(kind)]);
        request.extend(text.as_bytes());
        self.exchange_before(request, deadline).map(|_| ())
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn encoded_image(
        &mut self,
        deadline: Instant,
    ) -> Result<Vec<u8>, Error> {
        self.exchange_before(vec![READ_ENCODED_IMAGE], deadline)
            .map(|frame| frame.payload)
    }

    pub(crate) fn get_image(
        &mut self,
        deadline: Instant,
    ) -> Result<ClipboardImage, Error> {
        let frame = self.exchange_before(vec![READ_IMAGE], deadline)?;
        let (width, height) = frame
            .dimensions
            .ok_or_else(|| platform_error("Missing clipboard image dimensions"))?;
        let rgba = frame.payload;
        if (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            != Some(rgba.len())
        {
            return Err(platform_error("Invalid clipboard image dimensions"));
        }
        Ok(ClipboardImage {
            width,
            height,
            rgba,
        })
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    fn exchange_before(
        &mut self,
        request: Vec<u8>,
        deadline: Instant,
    ) -> Result<ReplyFrame<Vec<u8>>, Error> {
        check_deadline(deadline)?;
        let (reply, result) = mpsc::sync_channel(1);
        self.child
            .exchanges
            .try_send((request, reply, deadline))
            .map_err(|error| {
                self.failed = true;
                platform_error(error)
            })?;
        match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(frame)) => match frame.status {
                OK => Ok(frame),
                UNAVAILABLE => Err(Error::ContentNotAvailable),
                IMAGE_TOO_LARGE => Err(image_too_large()),
                OCCUPIED => Err(Error::ClipboardOccupied),
                CONVERSION_FAILED => Err(Error::ConversionFailure),
                UNSUPPORTED => Err(Error::ClipboardNotSupported),
                BACKEND_FAILED => {
                    self.failed = true;
                    Err(platform_error(String::from_utf8_lossy(&frame.payload)))
                }
                _ => {
                    self.failed = true;
                    Err(platform_error("Invalid clipboard worker reply"))
                }
            },
            Ok(Err(error)) => {
                self.failed = true;
                Err(platform_error(error))
            }
            Err(error) => {
                self.failed = true;
                Err(platform_error(error))
            }
        }
    }
}

pub(crate) fn check_deadline(deadline: Instant) -> Result<(), Error> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(request_timeout())
    }
}

pub(super) fn request_timeout() -> Error {
    platform_error("Clipboard request timed out")
}

impl Drop for ProcessClipboard {
    fn drop(&mut self) {
        stop_child(&self.child);
    }
}

fn run_transport(
    mut input: impl Write,
    mut output: impl Read,
    requests: mpsc::Receiver<Exchange>,
) {
    while let Ok((request, reply, deadline)) = requests.recv() {
        if Instant::now() >= deadline {
            let _ = reply.send(Err(io::ErrorKind::TimedOut.into()));
            continue;
        }
        let result = write_frame(&mut input, &request)
            .and_then(|()| read_reply(&mut output, request == [READ_IMAGE]));
        let failed = result.is_err();
        let _ = reply.send(result);
        if failed {
            break;
        }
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
    #[cfg(windows)]
    {
        let memory_job = windows::limit_worker_memory(NATIVE_WORKER_MEMORY_LIMIT);
        Some(run_worker(ArboardClipboard::new, |clipboard, request| {
            if (request == [READ_IMAGE] || request == [READ_ENCODED_IMAGE])
                && let Err(error) = &memory_job
            {
                return Err(platform_error(format!(
                    "Could not limit clipboard image decoding: {error}"
                )));
            }
            run_request(clipboard, request)
        }))
    }
    #[cfg(not(windows))]
    {
        Some(run_worker(ArboardClipboard::new, run_request))
    }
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

fn run_worker<Backend>(
    open_backend: impl FnOnce() -> Result<Backend, Error>,
    handle_request: impl Fn(&mut Backend, &[u8]) -> Result<WorkerReply, Error>,
) -> ExitCode {
    // Keep observing the owner pipe even while a native clipboard call
    // blocks. There is at most one request per exchange.
    let (send, receive) = mpsc::sync_channel(1);
    let initialized = Arc::new(AtomicBool::new(false));
    let owner_initialized = initialized.clone();
    if std::thread::Builder::new()
        .name("clipboard-owner".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(request) = read_frame(&mut input) {
                if send.try_send(request).is_err() {
                    exit_for_owner(1);
                }
            }
            exit_for_owner(i32::from(!owner_initialized.load(Ordering::Acquire)));
        })
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    let mut clipboard = match open_backend() {
        Ok(clipboard) => clipboard,
        Err(error) => {
            eprintln!("could not initialize the clipboard backend: {error}");
            return ExitCode::FAILURE;
        }
    };
    initialized.store(true, Ordering::Release);
    let mut output = io::stdout().lock();
    while let Ok(request) = receive.recv() {
        if request == [SHUTDOWN] {
            // Arboard hands clipboard contents to the X11 clipboard manager
            // when its last handle is dropped.
            drop(clipboard);
            let _ = write_frame(&mut output, &[OK]);
            return ExitCode::SUCCESS;
        }
        let response = handle_request(&mut clipboard, &request).unwrap_or_else(error_reply);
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

fn error_reply(error: Error) -> WorkerReply {
    let status = match error {
        Error::ContentNotAvailable => UNAVAILABLE,
        Error::ClipboardOccupied => OCCUPIED,
        Error::ClipboardNotSupported => UNSUPPORTED,
        Error::ConversionFailure => CONVERSION_FAILED,
        error => {
            let mut message = error.to_string();
            message.truncate(message.floor_char_boundary(1024));
            return WorkerReply::with_payload(BACKEND_FAILED, message.into_bytes());
        }
    };
    WorkerReply::status(status)
}

fn run_request(
    clipboard: &mut ArboardClipboard,
    request: &[u8],
) -> Result<WorkerReply, Error> {
    let response = match request {
        [PING] => WorkerReply::status(OK),
        [FORMATS, selection, action, body @ ..] => {
            let operation = formats::decode_operation(*action, body)?;
            let parts = native_formats(clipboard, decode_selection(*selection), operation)?;
            let mut payload = Vec::new();
            formats::encode(&parts, &mut payload);
            WorkerReply::with_payload(OK, payload)
        }
        [READ_TEXT, selection] => {
            let text = native_get(clipboard, decode_selection(*selection))?.text()?;
            if text.len() > TEXT_FRAME_LIMIT - 1 {
                return Err(Error::ConversionFailure);
            }
            WorkerReply::with_payload(OK, text.into_bytes())
        }
        [WRITE_TEXT, selection, text @ ..] => {
            if text.len() > TEXT_FRAME_LIMIT - 2 {
                return Err(Error::ConversionFailure);
            }
            let text = std::str::from_utf8(text).map_err(platform_error)?;
            native_set(clipboard, decode_selection(*selection))?.text(text)?;
            WorkerReply::status(OK)
        }
        #[cfg(any(target_os = "macos", windows))]
        [READ_ENCODED_IMAGE] => WorkerReply::with_payload(OK, encoded_image()?),
        [READ_IMAGE] => {
            let image = native_image(clipboard, ClipboardKind::Clipboard)?;
            if image.bytes.len() > crate::MAX_CLIPBOARD_IMAGE_BYTES {
                return Ok(WorkerReply::status(IMAGE_TOO_LARGE));
            }
            let width = u32::try_from(image.width).map_err(platform_error)?;
            let height = u32::try_from(image.height).map_err(platform_error)?;
            WorkerReply {
                status: OK,
                dimensions: Some((width, height)),
                payload: image.bytes,
            }
        }
        _ => return Err(platform_error("Unknown clipboard request")),
    };
    Ok(response)
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_frame_len(reader: &mut impl Read) -> io::Result<usize> {
    let len = read_u32(reader)? as usize;
    if len > FRAME_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Clipboard message too large",
        ));
    }
    Ok(len)
}

fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_frame_len(reader)?;
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_reply(
    reader: &mut impl Read,
    image: bool,
) -> io::Result<ReplyFrame<Vec<u8>>> {
    let len = read_frame_len(reader)?;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing clipboard reply status",
        ));
    }
    let mut status = [0];
    reader.read_exact(&mut status)?;
    let (dimensions, payload_len) = if image && status[0] == OK && len >= IMAGE_REPLY_HEADER_BYTES {
        (
            Some((read_u32(reader)?, read_u32(reader)?)),
            len - IMAGE_REPLY_HEADER_BYTES,
        )
    } else {
        (None, len - 1)
    };
    let mut payload = vec![0; payload_len];
    reader.read_exact(&mut payload)?;
    Ok(ReplyFrame {
        status: status[0],
        dimensions,
        payload,
    })
}

fn write_reply(
    writer: &mut impl Write,
    reply: &WorkerReply,
) -> io::Result<()> {
    let mut header = [0; IMAGE_REPLY_HEADER_BYTES];
    header[0] = reply.status;
    let header = if let Some((width, height)) = reply.dimensions {
        header[1..5].copy_from_slice(&width.to_le_bytes());
        header[5..].copy_from_slice(&height.to_le_bytes());
        &header[..]
    } else {
        &header[..1]
    };
    writer.write_all(&((header.len() + reply.payload.len()) as u32).to_le_bytes())?;
    writer.write_all(header)?;
    writer.write_all(&reply.payload)?;
    writer.flush()
}

fn write_frame(
    writer: &mut impl Write,
    bytes: &[u8],
) -> io::Result<()> {
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

fn encode_selection(kind: ClipboardKind) -> u8 {
    kind.index() as u8
}

fn decode_selection(kind: u8) -> ClipboardKind {
    if kind == 1 {
        ClipboardKind::Primary
    } else {
        ClipboardKind::Clipboard
    }
}

fn platform_error(error: impl std::fmt::Display) -> Error {
    Error::Unknown {
        description: error.to_string(),
    }
}

pub(super) fn image_too_large() -> Error {
    platform_error("Clipboard image exceeds the 128 MiB limit")
}

#[test]
fn image_frame_limit_includes_the_status_and_dimensions() {
    let frame_len = crate::MAX_CLIPBOARD_IMAGE_BYTES + 9;
    let mut max_header = io::Cursor::new((frame_len as u32).to_le_bytes());
    assert_eq!(read_frame_len(&mut max_header).unwrap(), frame_len);

    let mut oversized_header = io::Cursor::new((frame_len as u32 + 1).to_le_bytes());
    let error = read_frame(&mut oversized_header).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn image_reply_keeps_the_length_status_dimensions_and_pixels_in_wire_order() {
    const PIXELS: [u8; 4] = [0, 7, 127, 255];
    let reply = WorkerReply {
        status: OK,
        dimensions: Some((1, 1)),
        payload: Cow::Borrowed(&PIXELS),
    };
    let mut wire = Vec::new();
    write_reply(&mut wire, &reply).unwrap();
    assert_eq!(
        wire,
        [13, 0, 0, 0, OK, 1, 0, 0, 0, 1, 0, 0, 0, 0, 7, 127, 255]
    );
    let frame = read_reply(&mut wire.as_slice(), true).unwrap();
    assert_eq!(frame.status, OK);
    assert_eq!(frame.dimensions, Some((1, 1)));
    assert_eq!(frame.payload, PIXELS);
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn scripted_test_worker(
    script: &'static [(&'static [u8], &'static [u8])]
) -> (ProcessClipboard, std::thread::JoinHandle<()>) {
    use std::os::unix::net::UnixStream;

    let (client, mut server) = UnixStream::pair().unwrap();
    let timeout = crate::worker::REQUEST_TIMEOUT;
    server.set_read_timeout(Some(timeout)).unwrap();
    let peer = std::thread::spawn(move || {
        for (expected, response) in [(&[PING][..], &[OK][..])].iter().chain(script) {
            let request = read_frame(&mut server).expect("expected a clipboard request");
            assert_eq!(request, *expected, "unexpected clipboard request");
            write_frame(&mut server, response).unwrap();
        }
    });
    let (exchanges, requests) = mpsc::sync_channel(1);
    let input = client.try_clone().unwrap();
    std::thread::spawn(move || run_transport(input, client, requests));
    let mut clipboard = ProcessClipboard {
        child: Arc::new(WorkerChild {
            child: Mutex::new(None),
            exchanges,
        }),
        failed: false,
    };
    clipboard
        .exchange_before(vec![PING], Instant::now() + timeout)
        .unwrap();
    (clipboard, peer)
}

#[cfg(all(test, target_os = "linux"))]
fn open_test_worker(script: &str) -> ProcessClipboard {
    ProcessClipboard::open_command(
        Command::new("/bin/sh").args(["-c", script]),
        Instant::now() + crate::worker::REQUEST_TIMEOUT,
    )
    .unwrap()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::subprocess::assert_child_reaped;

    #[test]
    fn shutdown_closes_the_registry_while_a_platform_worker_is_starting() {
        let registry = Arc::new(WorkerChildren::new());
        let (started, start) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let opener_registry = registry.clone();
        let opener = std::thread::spawn(move || {
            ProcessClipboard::start(
                &opener_registry,
                Command::new("/bin/sleep").arg("30"),
                |command| {
                    let child = command.spawn()?;
                    started.send(child.id()).unwrap();
                    let _ = paused.recv();
                    Ok(child)
                },
                Instant::now() + Duration::from_secs(3),
            )
        });
        let pid = start.recv_timeout(Duration::from_secs(3)).unwrap();
        let (completed, done) = mpsc::channel();
        let shutdown = std::thread::spawn(move || {
            shutdown_children(
                &registry,
                Vec::new(),
                Instant::now() + Duration::from_millis(300),
            );
            completed.send(()).unwrap();
        });
        let completed_before_spawn = done.recv_timeout(Duration::from_secs(1)).is_ok();
        resume.send(()).unwrap();
        shutdown.join().unwrap();
        assert!(matches!(
            opener.join().unwrap(),
            Err(Error::Unknown { description }) if description == "Clipboard worker is shutting down"
        ));
        assert!(completed_before_spawn);
        assert_child_reaped(pid);
    }

    #[test]
    fn unsupported_and_missing_selections_have_distinct_worker_replies() {
        assert_eq!(error_reply(Error::ClipboardNotSupported).status, 6);
        assert_eq!(error_reply(Error::ContentNotAvailable).status, 1);
    }

    #[test]
    fn shutdown_request_drops_the_clipboard_backend_before_exit() {
        const DROP_FILE: &str = "TERM41_TEST_CLIPBOARD_DROP_FILE";
        if let Some(path) = std::env::var_os(DROP_FILE) {
            struct Ownership(std::ffi::OsString);
            impl Drop for Ownership {
                fn drop(&mut self) {
                    std::fs::write(&self.0, b"released").unwrap();
                }
            }
            assert_eq!(
                run_worker(|| Ok(Ownership(path)), |_, _| Ok(WorkerReply::status(OK))),
                ExitCode::SUCCESS
            );
            return;
        }
        let marker =
            std::env::temp_dir().join(format!("term41-clipboard-dropped-{}", std::process::id()));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker_process::tests::shutdown_request_drops_the_clipboard_backend_before_exit",
            ])
            .env(DROP_FILE, &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        write_frame(&mut input, &[SHUTDOWN]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("clipboard worker did not exit");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(std::fs::read(&marker).unwrap(), b"released");
        std::fs::remove_file(marker).unwrap();
    }

    #[test]
    fn owner_loss_stops_a_worker_blocked_in_its_backend() {
        #[cfg(all(test, target_os = "linux"))]
        use std::time::Duration;
        use std::time::Instant;
        use std::time::SystemTime;

        const READY_FILE: &str = "TERM41_TEST_CLIPBOARD_BLOCKED_BACKEND";
        if let Some(path) = std::env::var_os(READY_FILE) {
            let status = run_worker(
                || Ok(()),
                |_, _| {
                    std::fs::write(&path, []).unwrap();
                    loop {
                        std::thread::park();
                    }
                },
            );
            assert_eq!(status, ExitCode::SUCCESS);
            return;
        }

        let stamp = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let ready = std::env::temp_dir().join(format!(
            "term41-clipboard-blocked-{}-{stamp}",
            std::process::id()
        ));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker_process::tests::owner_loss_stops_a_worker_blocked_in_its_backend",
            ])
            .env(READY_FILE, &ready)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        write_frame(&mut input, &[PING]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = std::fs::remove_file(ready).is_ok();
        drop(input);
        let deadline = Instant::now() + Duration::from_secs(3);
        let stopped = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.success();
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(started, "test worker did not reach the backend call");
        assert!(stopped, "worker did not exit when the owner closed stdin");
    }

    #[test]
    fn image_retrieval_uses_the_remaining_request_budget() {
        let (exchanges, requests) = mpsc::sync_channel(1);
        let mut clipboard = ProcessClipboard {
            child: Arc::new(WorkerChild {
                child: Mutex::new(None),
                exchanges,
            }),
            failed: false,
        };
        // The caller already spent part of this request's budget on startup.
        let deadline = Instant::now() + Duration::from_millis(500);
        let read = std::thread::spawn(move || clipboard.get_image(deadline));
        let (request, reply, transport_deadline) =
            requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(request, [READ_IMAGE]);
        assert_eq!(transport_deadline, deadline);
        let pixels = [20, 40, 60, 255, 70, 80, 90, 128, 100, 110, 120, 0];
        reply
            .send(Ok(ReplyFrame {
                status: OK,
                dimensions: Some((3, 1)),
                payload: pixels.to_vec(),
            }))
            .unwrap();
        let image = read.join().unwrap().unwrap();
        assert_eq!((image.width, image.height), (3, 1));
        assert_eq!(image.rgba, pixels);
    }

    #[test]
    fn image_replies_reject_short_headers_and_inconsistent_payloads() {
        let (mut worker, peer) = scripted_test_worker(&[
            (b"\x03", b"\x00\x01\x00\x00\x00"),
            (
                b"\x03",
                b"\x00\x02\x00\x00\x00\x01\x00\x00\x00\x14\x28\x3c\xff",
            ),
        ]);
        for _ in 0..2 {
            assert!(
                worker
                    .get_image(Instant::now() + crate::worker::REQUEST_TIMEOUT)
                    .is_err()
            );
            assert!(!worker.failed());
        }
        peer.join().unwrap();
    }

    #[test]
    fn an_oversized_image_preserves_the_error_and_leaves_the_worker_usable() {
        let mut worker = open_test_worker(
            r"
dd bs=1 count=5 of=/dev/null
printf '\001\000\000\000\000'
dd bs=1 count=5 of=/dev/null
printf '\001\000\000\000\003'
dd bs=1 count=6 of=/dev/null
printf '\003\000\000\000\000ok'
",
        );

        let Err(error) = worker.get_image(Instant::now() + crate::worker::REQUEST_TIMEOUT) else {
            panic!("the worker accepted an oversized image");
        };
        assert!(matches!(
            error,
            Error::Unknown { description } if description == "Clipboard image exceeds the 128 MiB limit"
        ));
        assert!(!worker.failed());
        assert_eq!(
            worker
                .get(
                    ClipboardKind::Clipboard,
                    Instant::now() + crate::worker::REQUEST_TIMEOUT
                )
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn a_backend_error_marks_the_process_failed_without_disguising_the_error() {
        let mut worker = open_test_worker(
            r"
dd bs=1 count=5 of=/dev/null
printf '\001\000\000\000\000'
dd bs=1 count=6 of=/dev/null
printf '\005\000\000\000\002lost'
",
        );
        let error = worker
            .get(
                ClipboardKind::Clipboard,
                Instant::now() + crate::worker::REQUEST_TIMEOUT,
            )
            .unwrap_err();
        assert!(
            matches!(&error, Error::Unknown { description } if description == "lost"),
            "{error:?}"
        );
        assert!(worker.failed());
    }

    #[test]
    fn a_worker_can_be_reaped_while_the_transport_owns_the_pipes() {
        let mut worker =
            open_test_worker("printf '\\001\\000\\000\\000\\000'\nIFS= read -r unused");
        let child = worker.child.clone();
        let pid = child.child.lock().unwrap().as_ref().unwrap().id();
        let read = std::thread::spawn(move || {
            worker.get(
                ClipboardKind::Clipboard,
                Instant::now() + crate::worker::REQUEST_TIMEOUT,
            )
        });
        stop_child(&child);
        assert!(child.child.lock().unwrap().is_none());
        assert!(read.join().unwrap().is_err());
        assert_child_reaped(pid);
    }

    #[test]
    fn a_stalled_worker_times_out_and_is_reaped() {
        // Answer the initial ping, then wait indefinitely for an input
        // newline. Clipboard frames contain no newline in these requests.
        let mut worker =
            open_test_worker("printf '\\001\\000\\000\\000\\000'\nIFS= read -r unused");
        assert!(
            worker
                .get(
                    ClipboardKind::Clipboard,
                    Instant::now() + crate::worker::REQUEST_TIMEOUT
                )
                .is_err()
        );
        assert!(worker.failed());

        let pid = {
            let mut child = worker.child.child.lock().unwrap();
            let child = child.as_mut().unwrap();
            assert!(child.try_wait().unwrap().is_none());
            child.id()
        };
        drop(worker);
        let mut next = open_test_worker(
            r"
dd bs=1 count=5 of=/dev/null
printf '\001\000\000\000\000'
dd bs=1 count=6 of=/dev/null
printf '\003\000\000\000\000ok'
",
        );
        assert_eq!(
            next.get(
                ClipboardKind::Clipboard,
                Instant::now() + crate::worker::REQUEST_TIMEOUT
            )
            .unwrap(),
            "ok"
        );
        assert_child_reaped(pid);
    }
}

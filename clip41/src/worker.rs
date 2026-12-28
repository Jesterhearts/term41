//! Keep platform clipboard calls from blocking terminal and window threads
//! forever.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::ClipboardError;
use super::ClipboardImage;
use super::ClipboardKind;
use super::ClipboardWrite;
pub(super) use super::REQUEST_TIMEOUT;
use super::WriteAdmissionError;
use super::WriteOutcome;
use crate::mime::Operation;
use crate::mime::PasteFormats;
use crate::mime::PasteScope;
use crate::mime::Response;
mod backend;
mod scheduler;

use backend::WorkerBackend;
#[cfg(target_os = "linux")]
use scheduler::RawImageRead;
use scheduler::ScheduledRequest;
use scheduler::Scheduler;

thread_local! {
    static ON_CLIPBOARD_WORKER: Cell<bool> = const { Cell::new(false) };
}

type Reply<T> = SyncSender<Result<T, ClipboardError>>;
type TextCallback = Box<dyn FnOnce(Option<String>) + Send>;
type FormatCallback = Box<dyn FnOnce(Response) + Send>;
type PasteCallback = Box<dyn FnOnce(Option<PasteFormats>) + Send>;
pub(super) type ReadWake = Box<dyn FnOnce() + Send>;

enum Request {
    Paste(ClipboardKind, PasteScope, PasteCallback, Instant),
    Formats(ClipboardKind, Operation, FormatCallback, Instant),
    GetText(ClipboardKind, Reply<String>, Option<ReadWake>, Instant),
    ReadText(ClipboardKind, TextCallback, Instant),
    SetText(ClipboardKind, String, Reply<()>, Instant),
    SetSelections(ClipboardWrite, Instant),
    SetPrimarySelection(String, Instant),
    GetImage(Reply<ClipboardImage>, Instant),
    #[cfg(any(target_os = "macos", windows))]
    GetEncodedImage(Reply<Vec<u8>>, Instant),
    #[cfg(target_os = "linux")]
    BeginRawImage(SyncSender<RawImageRead>, Instant),
}

#[derive(Default)]
pub(super) struct ClipboardWorker {
    scheduler: Arc<Scheduler>,
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.scheduler.close();
    }
}

// An unexpected backend panic must leave future callers with a stopped worker.
struct WorkerExit<'a>(&'a Scheduler);

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

impl ClipboardWorker {
    pub(super) fn pending_write_deadline(&self) -> Option<Instant> {
        self.scheduler.pending_write_deadline()
    }
}

pub(super) fn spawn() -> Result<ClipboardWorker, String> {
    let worker = ClipboardWorker::default();
    let scheduler = worker.scheduler.clone();
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || run(&scheduler, WorkerBackend::default()))
        .map_err(|error| format!("could not start clipboard worker: {error}"))?;
    Ok(worker)
}

fn run(
    scheduler: &Arc<Scheduler>,
    mut backend: WorkerBackend,
) {
    let _exit = WorkerExit(scheduler);
    ON_CLIPBOARD_WORKER.set(true);
    let mut next = None;
    loop {
        let (request, ordered_after_copy) = match next.take() {
            Some(scheduled) => scheduled,
            None => {
                // An independent read can see a fresh selection set by another
                // app.
                backend.begin_independent_request();
                let Some(request) = scheduler.wait_for_request() else {
                    break;
                };
                (request, false)
            }
        };
        #[cfg(target_os = "linux")]
        if scheduler.take_image_observation() {
            backend.record_system_image();
        }
        let completion = execute_request(&mut backend, scheduler, request, ordered_after_copy);
        // Publish the next state before any completion can submit more work.
        let expired;
        (next, expired) = finish_request(scheduler);
        expired.run();
        completion.run();
    }
}

enum Completion {
    None,
    Paste(PasteCallback, Option<PasteFormats>),
    Formats(FormatCallback, Response),
    GetText(
        Reply<String>,
        Option<ReadWake>,
        Result<String, ClipboardError>,
    ),
    ReadText(TextCallback, Option<String>),
    SetText(Reply<()>, Result<(), ClipboardError>),
    SetSelections(Box<dyn FnOnce(WriteOutcome) + Send>, WriteOutcome),
    Image(
        Reply<ClipboardImage>,
        Result<ClipboardImage, ClipboardError>,
    ),
    #[cfg(any(target_os = "macos", windows))]
    EncodedImage(Reply<Vec<u8>>, Result<Vec<u8>, ClipboardError>),
    #[cfg(target_os = "linux")]
    RawImage(SyncSender<RawImageRead>, Option<RawImageRead>),
}

impl Completion {
    fn expired_read(request: Request) -> Self {
        match request {
            Request::Paste(_, _, callback, _) => Self::Paste(callback, None),
            Request::Formats(_, _, callback, _) => Self::Formats(callback, Response::Failed),
            Request::ReadText(_, callback, _) => Self::ReadText(callback, None),
            Request::GetText(_, reply, wake, _) => {
                Self::GetText(reply, wake, Err(ClipboardError::TimedOut))
            }
            _ => unreachable!("only ordered reads can use the deferred read slot"),
        }
    }

    fn run(self) {
        match self {
            Self::None => {}
            Self::Paste(callback, result) => complete_callback(callback, result),
            Self::Formats(callback, result) => complete_callback(callback, result),
            Self::ReadText(callback, result) => complete_callback(callback, result),
            Self::SetSelections(callback, result) => complete_callback(callback, result),
            Self::GetText(reply, wake, result) => {
                let _ = reply.send(result);
                if let Some(wake) = wake {
                    complete_callback(|()| wake(), ());
                }
            }
            Self::SetText(reply, result) => {
                let _ = reply.send(result);
            }
            Self::Image(reply, result) => {
                let _ = reply.send(result);
            }
            #[cfg(any(target_os = "macos", windows))]
            Self::EncodedImage(reply, result) => {
                let _ = reply.send(result);
            }
            #[cfg(target_os = "linux")]
            Self::RawImage(reply, result) => {
                if let Some(read) = result {
                    let _ = reply.send(read);
                }
            }
        }
    }
}

fn execute_request(
    backend: &mut WorkerBackend,
    scheduler: &Arc<Scheduler>,
    request: Request,
    ordered_after_copy: bool,
) -> Completion {
    match request {
        Request::Paste(kind, scope, callback, deadline) => Completion::Paste(
            callback,
            backend.paste(kind, scope, ordered_after_copy, deadline),
        ),
        Request::Formats(kind, operation, callback, deadline) => {
            let result = backend.formats(kind, operation, ordered_after_copy, deadline);
            if matches!(result, Response::Written(_)) {
                note_copy(scheduler, kind);
            }
            Completion::Formats(callback, result)
        }
        Request::GetText(kind, reply, wake, deadline) => Completion::GetText(
            reply,
            wake,
            backend.get_before(kind, ordered_after_copy, deadline),
        ),
        Request::ReadText(kind, callback, deadline) => Completion::ReadText(
            callback,
            backend.get_before(kind, ordered_after_copy, deadline).ok(),
        ),
        Request::SetText(kind, text, reply, deadline) => Completion::SetText(
            reply,
            apply_copy(backend, scheduler, kind, &text, deadline).map(|_| ()),
        ),
        Request::SetSelections(write, deadline) => {
            let outcome = write
                .kinds
                .into_iter()
                .map(|kind| {
                    apply_copy(backend, scheduler, kind, &write.text, deadline).unwrap_or_else(
                        |error| {
                            log::warn!("clipboard set failed: {error}");
                            WriteOutcome::Failed
                        },
                    )
                })
                .reduce(WriteOutcome::combine)
                .unwrap_or(WriteOutcome::System);
            match write.completed {
                Some(callback) => Completion::SetSelections(callback, outcome),
                None => Completion::None,
            }
        }
        Request::SetPrimarySelection(text, deadline) => {
            backend.set_primary_before(&text, deadline);
            Completion::None
        }
        Request::GetImage(reply, deadline) => Completion::Image(reply, backend.get_image(deadline)),
        #[cfg(any(target_os = "macos", windows))]
        Request::GetEncodedImage(reply, deadline) => {
            Completion::EncodedImage(reply, backend.get_encoded_image(deadline))
        }
        #[cfg(target_os = "linux")]
        Request::BeginRawImage(reply, deadline) => {
            Completion::RawImage(reply, RawImageRead::begin(scheduler, deadline))
        }
    }
}

fn apply_copy(
    backend: &mut WorkerBackend,
    scheduler: &Scheduler,
    kind: ClipboardKind,
    text: &str,
    deadline: Instant,
) -> Result<WriteOutcome, ClipboardError> {
    let outcome = backend.set(kind, text, deadline)?;
    note_copy(scheduler, kind);
    Ok(outcome)
}

fn note_copy(
    _scheduler: &Scheduler,
    _kind: ClipboardKind,
) {
    #[cfg(target_os = "linux")]
    _scheduler.note_copy(_kind);
}

fn complete_callback<T>(
    callback: impl FnOnce(T),
    result: T,
) {
    if !utils41::run_isolated(|| callback(result)) {
        log::warn!("clipboard completion callback panicked");
    }
}

fn finish_request(scheduler: &Scheduler) -> (Option<ScheduledRequest>, Completion) {
    let (next, expired) = scheduler.finish_and_pop();
    (
        next,
        expired.map_or(Completion::None, Completion::expired_read),
    )
}

fn send(
    worker: &ClipboardWorker,
    request: Request,
) -> Result<(), String> {
    admit(worker, request, false)
}

fn admit(
    worker: &ClipboardWorker,
    request: Request,
    read_after_write: bool,
) -> Result<(), String> {
    try_admit(worker, request, read_after_write).map_err(|(error, _)| error.to_string())
}

fn try_admit(
    worker: &ClipboardWorker,
    request: Request,
    read_after_write: bool,
) -> Result<(), (WriteAdmissionError, Request)> {
    worker.scheduler.admit(request, read_after_write)
}

fn receive<T>(
    reply: Receiver<Result<T, ClipboardError>>,
    timeout: Duration,
) -> Result<T, String> {
    reply
        .recv_timeout(timeout)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => "clipboard request timed out".to_owned(),
            mpsc::RecvTimeoutError::Disconnected => "clipboard worker stopped".to_owned(),
        })?
        .map_err(|error| error.to_string())
}

fn check_blocking_request() -> Result<(), String> {
    // Completion callbacks run on the same thread that processes requests.
    // Reject before admission so the callback cannot queue work it would wait
    // for.
    if ON_CLIPBOARD_WORKER.get() {
        return Err("cannot wait for a clipboard request on the clipboard worker".to_owned());
    }
    Ok(())
}

pub(super) fn paste_formats(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
    scope: PasteScope,
    deadline: Instant,
    callback: PasteCallback,
) -> bool {
    admit(
        worker,
        Request::Paste(kind, scope, callback, deadline),
        true,
    )
    .is_ok()
}

pub(super) fn submit_formats(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
    operation: Operation,
    deadline: Instant,
    callback: FormatCallback,
) -> bool {
    admit(
        worker,
        Request::Formats(kind, operation, callback, deadline),
        true,
    )
    .is_ok()
}

pub(super) fn get_text(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
) -> Result<String, String> {
    check_blocking_request()?;
    let reply_rx = begin_get_text(worker, kind, None, false)?;
    receive(reply_rx, REQUEST_TIMEOUT)
}

fn begin_get_text(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
    wake: Option<ReadWake>,
    read_after_write: bool,
) -> Result<Receiver<Result<String, ClipboardError>>, String> {
    begin_get_text_before(
        worker,
        kind,
        wake,
        read_after_write,
        Instant::now() + REQUEST_TIMEOUT,
    )
}

pub(super) fn begin_get_text_before(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
    wake: Option<ReadWake>,
    read_after_write: bool,
    deadline: Instant,
) -> Result<Receiver<Result<String, ClipboardError>>, String> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    admit(
        worker,
        Request::GetText(kind, reply_tx, wake, deadline),
        read_after_write,
    )?;
    Ok(reply_rx)
}

pub(super) fn read_text_async(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
    callback: TextCallback,
) -> bool {
    admit(
        worker,
        Request::ReadText(kind, callback, Instant::now() + REQUEST_TIMEOUT),
        true,
    )
    .is_ok()
}

pub(super) fn set_text(
    worker: &ClipboardWorker,
    kind: ClipboardKind,
    text: &str,
) -> Result<(), String> {
    check_blocking_request()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    send(
        worker,
        Request::SetText(kind, text.to_owned(), reply_tx, deadline),
    )?;
    receive(reply_rx, deadline.saturating_duration_since(Instant::now()))
}

pub(super) fn try_set_selections_before(
    worker: &ClipboardWorker,
    write: ClipboardWrite,
    deadline: Instant,
) -> Result<(), (WriteAdmissionError, ClipboardWrite)> {
    try_admit(worker, Request::SetSelections(write, deadline), false).map_err(|(error, request)| {
        let Request::SetSelections(write, _) = request else {
            unreachable!("admission rejected a different clipboard request");
        };
        (error, write)
    })
}

pub(super) fn set_primary_selection(
    worker: &ClipboardWorker,
    text: String,
) -> Result<(), String> {
    send(
        worker,
        Request::SetPrimarySelection(text, Instant::now() + REQUEST_TIMEOUT),
    )
}

pub(super) fn get_image(worker: &ClipboardWorker) -> Result<ClipboardImage, String> {
    check_blocking_request()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    send(worker, Request::GetImage(reply_tx, deadline))?;
    receive(reply_rx, deadline.saturating_duration_since(Instant::now()))
}

#[cfg(any(target_os = "macos", windows))]
pub(super) fn get_raw_image(worker: &ClipboardWorker) -> Option<Vec<u8>> {
    check_blocking_request().ok()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    send(worker, Request::GetEncodedImage(tx, deadline)).ok()?;
    receive(rx, deadline.saturating_duration_since(Instant::now())).ok()
}

#[cfg(target_os = "linux")]
fn begin_raw_image(
    worker: &ClipboardWorker,
    deadline: Instant,
) -> Option<RawImageRead> {
    check_blocking_request().ok()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    send(worker, Request::BeginRawImage(reply_tx, deadline)).ok()?;
    reply_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

#[cfg(target_os = "linux")]
pub(super) fn get_raw_image(worker: &ClipboardWorker) -> Option<Vec<u8>> {
    // Each of the two backends can try both formats.
    let deadline =
        Instant::now() + 4 * super::subprocess::RAW_CLIPBOARD_HELPER_TIMEOUT + REQUEST_TIMEOUT;
    let mut read = begin_raw_image(worker, deadline)?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("clipboard-raw-image".into())
        .spawn(move || {
            let bytes = (Instant::now() < deadline)
                .then(crate::linux::read_raw_image_bytes)
                .flatten();
            read.observed = bytes.is_some();
            drop(read);
            let _ = reply_tx.send(bytes);
        })
        .ok()?;
    reply_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
}

#[cfg(test)]
mod tests {

    use super::super::Backend;
    use super::super::Clipboard;
    #[cfg(target_os = "linux")]
    use super::super::worker_process::scripted_test_worker;
    use super::backend::FallbackText;
    #[cfg(target_os = "linux")]
    use super::backend::PlatformClipboard;
    use super::backend::RECONNECT_INTERVAL;
    use super::*;

    fn take_ready(worker: &ClipboardWorker) -> Option<Request> {
        worker.scheduler.take_ready()
    }

    fn complete<T>(
        scheduler: &Scheduler,
        reply: Reply<T>,
        result: Result<T, ClipboardError>,
    ) {
        assert!(finish_request(scheduler).0.is_none());
        let _ = reply.send(result);
    }

    fn disconnected_backend(retry_after: Duration) -> WorkerBackend {
        WorkerBackend {
            retry_at: Some(Instant::now() + retry_after),
            ..Default::default()
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mime_reads_fail_if_starting_the_backend_uses_the_deadline() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        const WORKER: &str = "TERM41_TEST_STALLED_MIME_WORKER";
        if let Some(path) = std::env::var_os(WORKER) {
            crate::configure_platform_worker(path.into());
            let kind = ClipboardKind::Clipboard;
            for operation in [
                Operation::List,
                Operation::Read(vec![crate::mime::TEXT.into()]),
            ] {
                let mut backend = WorkerBackend::default();
                backend.fallback[kind.index()] = FallbackText::Local("old contents".into());
                let deadline = Instant::now() + Duration::from_millis(100);
                let response = backend.formats(kind, operation, false, deadline);
                assert!(Instant::now() >= deadline);
                assert!(backend.retry_at.is_some());
                assert!(matches!(response, Response::Failed));
            }
            return;
        }

        let path =
            std::env::temp_dir().join(format!("term41-stalled-mime-worker-{}", std::process::id()));
        fs::write(&path, b"#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker::tests::mime_reads_fail_if_starting_the_backend_uses_the_deadline",
            ])
            .env(WORKER, &path)
            .output();
        fs::remove_file(path).unwrap();
        let output = output.unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn read_image_keeps_the_public_wording_for_size_and_deadline_errors() {
        let worker = ClipboardWorker::default();
        let scheduler = worker.scheduler.clone();
        let clipboard = Clipboard {
            backend: Arc::new(Backend::Real(worker)),
        };
        let server = thread::spawn(move || {
            for error in [ClipboardError::TooLarge, ClipboardError::TimedOut] {
                let Some(Request::GetImage(reply, _)) = scheduler.wait_for_request() else {
                    panic!("expected an image request");
                };
                complete(&scheduler, reply, Err(error));
            }
        });
        for expected in [
            "Unknown error while interacting with the clipboard: Clipboard image exceeds the 128 \
             MiB limit",
            "Unknown error while interacting with the clipboard: Clipboard request timed out",
        ] {
            let Err(error) = clipboard.read_image() else {
                panic!("expected an image error");
            };
            assert_eq!(error, expected);
        }
        server.join().unwrap();
    }

    #[test]
    fn an_expired_mime_write_blocks_ordered_reads_of_old_contents() {
        let kind = ClipboardKind::Clipboard;
        let other = ClipboardKind::Primary;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        for name in [crate::mime::TEXT, "application/test"] {
            let mut backend = disconnected_backend(RECONNECT_INTERVAL);
            backend.set(kind, "older", deadline).unwrap();
            backend.set(other, "other selection", deadline).unwrap();
            let write = Operation::Write(vec![(name.into(), b"new".as_slice().into())]);

            assert!(matches!(
                backend.formats(kind, write, false, Instant::now()),
                Response::Failed
            ));
            assert!(matches!(
                backend.get(kind, true),
                Err(ClipboardError::ContentNotAvailable)
            ));
            assert!(
                backend
                    .paste(kind, PasteScope::All, true, deadline)
                    .is_none()
            );
            assert_eq!(backend.get(other, true).unwrap(), "other selection");
            assert_eq!(backend.get(kind, false).unwrap(), "older");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn paste_uses_only_the_first_offered_text_alias_in_both_scopes() {
        let names = b"text/plain;charset=utf-8 text/html text/plain";
        const LIST_RESPONSE: &[u8] =
            b"\x00.\x00\x2d\x00\x00\x00text/plain;charset=utf-8 text/html text/plain";
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x05\x00\x00", LIST_RESPONSE),
            (
                b"\x05\x00\x01text/plain;charset=utf-8\x00",
                b"\x00text/plain;charset=utf-8\x00\x05\x00\x00\x00first",
            ),
            (b"\x05\x00\x00", LIST_RESPONSE),
            (
                b"\x05\x00\x01text/plain;charset=utf-8\x00text/html\x00",
                b"\x00text/plain;charset=utf-8\x00\x05\x00\x00\x00first\
                  text/html\x00\x04\x00\x00\x00rich",
            ),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let expected = [
            (crate::mime::UTF8.into(), b"first".as_slice().into()),
            ("text/html".into(), b"rich".as_slice().into()),
        ];
        for (scope, count) in [(PasteScope::Text, 1), (PasteScope::All, 2)] {
            let snapshot = backend
                .paste(
                    ClipboardKind::Clipboard,
                    scope,
                    false,
                    Instant::now() + REQUEST_TIMEOUT,
                )
                .unwrap();
            assert_eq!(&*snapshot.names, names);
            assert_eq!(snapshot.parts, expected[..count]);
        }
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_paste_snapshot_fails_when_the_requested_data_cannot_be_read() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x05\x00\x00", b"\x00.\x00\x0a\x00\x00\x00text/plain"),
            (b"\x05\x00\x01text/plain\x00", b"\x04"),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let snapshot = backend.paste(
            ClipboardKind::Clipboard,
            PasteScope::Text,
            false,
            Instant::now() + REQUEST_TIMEOUT,
        );
        assert!(snapshot.is_none());
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_primary_reads_use_local_text_for_both_text_and_mime() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x01\x01", b"\x06"),
            (
                b"\x05\x01\x01text/plain;charset=utf-8\x00text/html\x00",
                b"\x06",
            ),
            (b"\x05\x01\x01text/plain\x00", b"\x00"),
        ]);
        let kind = ClipboardKind::Primary;
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        backend.fallback[kind.index()] = FallbackText::Local("primary".into());
        assert_eq!(backend.get(kind, false).unwrap(), "primary");

        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let read = Operation::Read(vec![crate::mime::UTF8.into(), "text/html".into()]);
        let Response::Data(parts) = backend.formats(kind, read, false, deadline) else {
            panic!("expected local primary text");
        };
        assert_eq!(
            parts,
            [(crate::mime::UTF8.into(), b"primary".as_slice().into())]
        );

        let read = Operation::Read(vec![crate::mime::TEXT.into()]);
        let Response::Data(parts) = backend.formats(kind, read, false, deadline) else {
            panic!("expected an empty system selection");
        };
        assert!(parts.is_empty());
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_text_paste_preserves_names_when_no_text_format_is_offered() {
        let (clipboard, peer) =
            scripted_test_worker(&[(b"\x05\x00\x00", b"\x00.\x00\x09\x00\x00\x00image/png")]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let snapshot = backend
            .paste(
                ClipboardKind::Clipboard,
                PasteScope::Text,
                false,
                Instant::now() + REQUEST_TIMEOUT,
            )
            .unwrap();
        assert_eq!(&*snapshot.names, b"image/png");
        assert!(snapshot.parts.is_empty());
        peer.join().unwrap();
    }

    fn begin_set_selections(
        worker: &ClipboardWorker,
        kinds: Vec<ClipboardKind>,
        text: String,
        completed: Box<dyn FnOnce(WriteOutcome) + Send>,
    ) -> Result<(), WriteAdmissionError> {
        try_set_selections_before(
            worker,
            ClipboardWrite {
                kinds,
                text,
                completed: Some(completed),
            },
            Instant::now() + REQUEST_TIMEOUT,
        )
        .map_err(|(error, _)| error)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_raw_image_read_cannot_overtake_an_accepted_copy() {
        let worker = ClipboardWorker::default();
        let (completed, result) = mpsc::channel();
        let clipboard = ClipboardKind::Clipboard;
        begin_set_selections(
            &worker,
            vec![clipboard],
            "copied text".into(),
            Box::new(move |outcome| completed.send(outcome).unwrap()),
        )
        .unwrap();

        assert!(begin_raw_image(&worker, Instant::now() + REQUEST_TIMEOUT).is_none());

        let server = run_local_worker(&worker);
        assert_eq!(
            result.recv_timeout(REQUEST_TIMEOUT).unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(get_text(&worker, clipboard).unwrap(), "copied text");
        drop(worker);
        server.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_images_invalidate_only_ordinary_clipboard_fallback_text() {
        let worker = ClipboardWorker::default();
        let server = run_local_worker(&worker);
        let clipboard = ClipboardKind::Clipboard;
        let primary = ClipboardKind::Primary;
        set_text(&worker, clipboard, "copied text").unwrap();
        set_text(&worker, primary, "selected text").unwrap();

        let begin = || begin_raw_image(&worker, Instant::now() + REQUEST_TIMEOUT);
        drop(begin().unwrap());
        assert_eq!(get_text(&worker, clipboard).unwrap(), "copied text");

        let mut raw_read = begin().unwrap();
        raw_read.observed = true;
        drop(raw_read);
        assert_eq!(
            get_text(&worker, clipboard).unwrap_err(),
            ClipboardError::ContentNotAvailable.to_string()
        );
        assert_eq!(get_text(&worker, primary).unwrap(), "selected text");

        set_text(&worker, clipboard, "new copy").unwrap();
        assert_eq!(get_text(&worker, clipboard).unwrap(), "new copy");
        drop(worker);
        server.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn text_copy_and_paste_complete_while_a_raw_image_read_is_active() {
        let worker = ClipboardWorker::default();
        let server = run_local_worker(&worker);
        let kind = ClipboardKind::Clipboard;
        set_text(&worker, kind, "previous copy").unwrap();

        let begin = || begin_raw_image(&worker, Instant::now() + REQUEST_TIMEOUT);
        let mut raw_read = begin().unwrap();
        assert!(begin().is_none());
        assert_eq!(get_text(&worker, kind).unwrap(), "previous copy");

        let (completed, result) = mpsc::channel();
        begin_set_selections(
            &worker,
            vec![kind],
            "new copy".into(),
            Box::new(move |outcome| completed.send(outcome).unwrap()),
        )
        .unwrap();
        let paste = begin_get_text(&worker, kind, None, true).unwrap();
        assert_eq!(
            result.recv_timeout(REQUEST_TIMEOUT).unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(receive(paste, REQUEST_TIMEOUT).unwrap(), "new copy");

        assert!(begin().is_none());
        raw_read.observed = true;
        drop(raw_read);
        assert_eq!(get_text(&worker, kind).unwrap(), "new copy");
        assert!(begin().is_some());
        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn a_system_write_is_reported_even_if_another_selection_is_local_only() {
        assert_eq!(
            WriteOutcome::System.combine(WriteOutcome::LocalOnly),
            WriteOutcome::System
        );
        assert_eq!(
            WriteOutcome::LocalOnly.combine(WriteOutcome::System),
            WriteOutcome::System
        );
        assert_eq!(
            WriteOutcome::System.combine(WriteOutcome::Failed),
            WriteOutcome::Failed
        );
    }

    #[test]
    fn completion_callbacks_cannot_queue_blocking_requests_on_their_worker() {
        let worker = ClipboardWorker::default();
        let worker = Arc::new(worker);
        let scheduler = worker.scheduler.clone();
        let backend = disconnected_backend(RECONNECT_INTERVAL);
        let server = thread::spawn(move || run(&scheduler, backend));

        let kind = ClipboardKind::Clipboard;
        let (completed, result) = mpsc::channel();
        let other_handle = worker.clone();
        begin_set_selections(
            &worker,
            vec![kind],
            "copied".into(),
            Box::new(move |outcome| {
                let read = get_text(&other_handle, kind);
                let write = set_text(&other_handle, kind, "unexpected copy");
                completed.send((outcome, read, write)).unwrap();
            }),
        )
        .unwrap();
        let (outcome, read, write) = result.recv_timeout(RECONNECT_INTERVAL).unwrap();
        let expected = "cannot wait for a clipboard request on the clipboard worker";
        assert_eq!(outcome, WriteOutcome::LocalOnly);
        assert_eq!(read.unwrap_err(), expected);
        assert_eq!(write.unwrap_err(), expected);

        let (completed, result) = mpsc::channel();
        let other_handle = worker.clone();
        assert!(read_text_async(
            &worker,
            kind,
            Box::new(move |text| {
                let image_error = get_image(&other_handle).err();
                completed.send((text, image_error)).unwrap();
            }),
        ));
        let (text, image_error) = result.recv_timeout(RECONNECT_INTERVAL).unwrap();
        assert_eq!(text.as_deref(), Some("copied"));
        assert_eq!(image_error.as_deref(), Some(expected));
        assert_eq!(get_text(&worker, kind).unwrap(), "copied");

        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn a_panicking_read_callback_leaves_the_worker_available() {
        struct PanicsOnDrop;

        impl Drop for PanicsOnDrop {
            fn drop(&mut self) {
                panic!("panic payload failed to drop");
            }
        }

        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        let (completed, result) = mpsc::channel();
        let server = run_local_worker(&worker);
        set_text(&worker, kind, "copied").unwrap();
        assert!(read_text_async(
            &worker,
            kind,
            Box::new(move |text| {
                completed.send(text).unwrap();
                std::panic::panic_any(PanicsOnDrop);
            }),
        ));

        assert_eq!(
            result.recv_timeout(REQUEST_TIMEOUT).unwrap().as_deref(),
            Some("copied")
        );
        assert_eq!(get_text(&worker, kind).unwrap(), "copied");
        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn a_panicking_write_callback_preserves_the_ordered_read() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        let (completed, result) = mpsc::channel();
        begin_set_selections(
            &worker,
            vec![kind],
            "copied".into(),
            Box::new(move |outcome| {
                completed.send(outcome).unwrap();
                panic!("write callback failed");
            }),
        )
        .unwrap();
        let read = begin_get_text(&worker, kind, None, true).unwrap();

        let server = run_local_worker(&worker);
        assert_eq!(
            result.recv_timeout(REQUEST_TIMEOUT).unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(receive(read, REQUEST_TIMEOUT).unwrap(), "copied");
        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn a_panicking_expired_read_callback_preserves_the_next_write() {
        let worker = ClipboardWorker::default();
        let (completed, result) = mpsc::channel();
        let kind = ClipboardKind::Primary;
        set_primary_selection(&worker, "first".into()).unwrap();
        admit(
            &worker,
            Request::ReadText(
                kind,
                Box::new(move |text| {
                    completed.send(text).unwrap();
                    panic!("expired read callback failed");
                }),
                Instant::now(),
            ),
            true,
        )
        .unwrap();
        set_primary_selection(&worker, "later".into()).unwrap();

        let server = run_local_worker(&worker);
        assert_eq!(result.recv_timeout(REQUEST_TIMEOUT).unwrap(), None);
        let read = begin_get_text(&worker, kind, None, true).unwrap();
        assert_eq!(receive(read, REQUEST_TIMEOUT).unwrap(), "later");
        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn a_pending_clipboard_read_wakes_with_its_result_ready() {
        use super::super::ClipboardRead;

        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "copied".into(), Box::new(|_| {})).unwrap();

        let clipboard = Clipboard {
            backend: Arc::new(Backend::Real(worker)),
        };
        let (wake, notified) = mpsc::channel();
        let ClipboardRead::Pending(read) = clipboard
            .begin_read_with_wake(kind, Some(move || wake.send(()).unwrap()))
            .unwrap()
        else {
            panic!("expected an asynchronous worker read");
        };
        let Backend::Real(worker) = clipboard.backend.as_ref() else {
            unreachable!();
        };
        let server = run_local_worker(worker);
        notified.recv_timeout(REQUEST_TIMEOUT).unwrap();
        assert_eq!(read.poll(), std::task::Poll::Ready(Some("copied".into())));
        drop(clipboard);
        server.join().unwrap();
    }

    #[test]
    fn an_expired_ordered_read_wakes_its_consumer() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "copied".into(), Box::new(|_| {})).unwrap();

        let (reply, result) = mpsc::sync_channel(1);
        let (wake, notified) = mpsc::channel();
        admit(
            &worker,
            Request::GetText(
                kind,
                reply,
                Some(Box::new(move || wake.send(result.try_recv()).unwrap())),
                Instant::now(),
            ),
            true,
        )
        .unwrap();
        let server = run_local_worker(&worker);
        assert!(matches!(
            notified.recv_timeout(REQUEST_TIMEOUT).unwrap(),
            Ok(Err(ClipboardError::TimedOut))
        ));
        drop(worker);
        server.join().unwrap();
    }

    fn run_local_worker(worker: &ClipboardWorker) -> thread::JoinHandle<()> {
        let scheduler = worker.scheduler.clone();
        let backend = disconnected_backend(RECONNECT_INTERVAL);
        thread::spawn(move || run(&scheduler, backend))
    }

    #[test]
    fn empty_selection_writes_complete_inline_even_if_the_worker_is_busy() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "pending".into(), Box::new(|_| {})).unwrap();
        let deadline = worker.pending_write_deadline();
        assert!(deadline.is_some());
        let real = Clipboard {
            backend: Arc::new(Backend::Real(worker)),
        };
        let local = Clipboard::in_memory();
        local.set(kind, "previous");

        for clipboard in [&real, &local] {
            let (completed, result) = mpsc::channel();
            assert!(
                clipboard.write_text_async(vec![], "unused".into(), move |outcome| {
                    completed.send(outcome).unwrap();
                })
            );
            assert_eq!(result.try_recv(), Ok(WriteOutcome::System));
        }

        assert_eq!(local.get(kind).as_deref(), Some("previous"));
        let Backend::Real(worker) = real.backend.as_ref() else {
            unreachable!();
        };
        assert_eq!(worker.pending_write_deadline(), deadline);
        assert!(matches!(
            take_ready(worker),
            Some(Request::SetSelections(..))
        ));
        assert!(finish_request(&worker.scheduler).0.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unsupported_primary_selection_falls_back_without_affecting_the_system_clipboard() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x02\x01primary", b"\x06"),
            (b"\x02\x00copied", b"\x00"),
            (b"\x01\x00", b"\x00external"),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let primary = ClipboardKind::Primary;
        let clipboard = ClipboardKind::Clipboard;
        assert_eq!(
            backend
                .set(primary, "primary", Instant::now() + REQUEST_TIMEOUT)
                .unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(
            backend
                .set(clipboard, "copied", Instant::now() + REQUEST_TIMEOUT)
                .unwrap(),
            WriteOutcome::System
        );
        assert_eq!(backend.get(primary, true).unwrap(), "primary");
        assert_eq!(backend.get(clipboard, true).unwrap(), "external");
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_queued_read_keeps_the_local_copy_after_the_system_backend_recovers() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "local copy".into(), Box::new(|_| {})).unwrap();
        let read = begin_get_text(&worker, kind, None, true).unwrap();
        let Request::SetSelections(ClipboardWrite { text, .. }, deadline) =
            take_ready(&worker).unwrap()
        else {
            panic!("expected the copy first");
        };
        let mut backend = disconnected_backend(RECONNECT_INTERVAL);
        assert_eq!(
            backend.set(kind, &text, deadline).unwrap(),
            WriteOutcome::LocalOnly
        );

        let (clipboard, peer) = scripted_test_worker(&[(b"\x01\x00", b"\x00external")]);
        backend.clipboard = Some(PlatformClipboard::Process(clipboard));
        let Some((Request::GetText(kind, reply, _, deadline), ordered_after_copy)) =
            finish_request(&worker.scheduler).0
        else {
            panic!("expected the queued read");
        };
        reply
            .send(backend.get_before(kind, ordered_after_copy, deadline))
            .unwrap();
        assert_eq!(read.recv().unwrap().unwrap(), "local copy");

        assert!(finish_request(&worker.scheduler).0.is_none());
        let scheduler = worker.scheduler.clone();
        let server = thread::spawn(move || run(&scheduler, backend));
        assert_eq!(get_text(&worker, kind).unwrap(), "external");
        drop(worker);
        server.join().unwrap();
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn losing_the_system_backend_does_not_turn_a_system_copy_into_a_local_copy() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x02\x01primary", b"\x06"),
            (b"\x02\x00older", b"\x06"),
            (b"\x02\x00copied", b"\x00"),
            (b"\x01\x00", b"\x06"),
            (b"\x01\x00", b"\x02lost"),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let primary = ClipboardKind::Primary;
        let clipboard = ClipboardKind::Clipboard;
        assert_eq!(
            backend
                .set(primary, "primary", Instant::now() + REQUEST_TIMEOUT)
                .unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(
            backend
                .set(clipboard, "older", Instant::now() + REQUEST_TIMEOUT)
                .unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(
            backend
                .set(clipboard, "copied", Instant::now() + REQUEST_TIMEOUT)
                .unwrap(),
            WriteOutcome::System
        );
        assert!(matches!(
            backend.get(clipboard, true),
            Err(ClipboardError::ContentNotAvailable)
        ));
        assert!(backend.clipboard.is_some());
        assert!(matches!(
            backend.get(clipboard, false),
            Err(ClipboardError::BackendFailed(description)) if description == "lost"
        ));
        assert!(backend.clipboard.is_none());
        assert!(matches!(
            backend.get(clipboard, false),
            Err(ClipboardError::ContentNotAvailable)
        ));
        assert_eq!(backend.get(primary, false).unwrap(), "primary");
        assert_eq!(
            backend
                .set(clipboard, "local", Instant::now() + REQUEST_TIMEOUT)
                .unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(backend.get(clipboard, true).unwrap(), "local");
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_system_read_supersedes_only_its_own_local_selection() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x02\x01primary", b"\x06"),
            (b"\x02\x00older", b"\x06"),
            (b"\x01\x00", b"\x00external"),
            (b"\x01\x00", b"\x02lost"),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let primary = ClipboardKind::Primary;
        let clipboard = ClipboardKind::Clipboard;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        backend.set(primary, "primary", deadline).unwrap();
        backend.set(clipboard, "older", deadline).unwrap();
        assert_eq!(backend.get(clipboard, false).unwrap(), "external");
        assert!(backend.get(clipboard, false).is_err());
        assert!(backend.clipboard.is_none());
        assert!(matches!(
            backend.get(clipboard, false),
            Err(ClipboardError::ContentNotAvailable)
        ));
        assert_eq!(backend.get(primary, false).unwrap(), "primary");
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_system_image_read_supersedes_local_clipboard_text_but_preserves_primary() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x02\x01primary", b"\x06"),
            (b"\x02\x00older", b"\x06"),
            (
                b"\x03",
                b"\x00\x01\x00\x00\x00\x01\x00\x00\x00\xff\x00\x00\xff",
            ),
            (b"\x01\x00", b"\x02lost"),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let primary = ClipboardKind::Primary;
        let clipboard = ClipboardKind::Clipboard;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        backend.set(primary, "primary", deadline).unwrap();
        backend.set(clipboard, "older", deadline).unwrap();
        let image = backend.get_image(deadline).unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.rgba, [255, 0, 0, 255]);
        assert!(backend.get(clipboard, false).is_err());
        assert!(backend.clipboard.is_none());
        assert!(matches!(
            backend.get(clipboard, false),
            Err(ClipboardError::ContentNotAvailable)
        ));
        assert_eq!(backend.get(primary, false).unwrap(), "primary");
        peer.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supported_selection_errors_do_not_read_or_overwrite_the_local_buffer() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x01\x01", b"\x01"),
            (b"\x02\x01blocked", b"\x04"),
            (b"\x01\x01", b"\x05"),
        ]);
        let mut backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let kind = ClipboardKind::Primary;
        backend.fallback[kind.index()] = FallbackText::Local("previous selection".into());
        assert!(matches!(
            backend.get(kind, false),
            Err(ClipboardError::ContentNotAvailable)
        ));
        assert!(matches!(
            backend.set(kind, "blocked", Instant::now() + REQUEST_TIMEOUT),
            Err(ClipboardError::Occupied)
        ));
        assert!(matches!(
            backend.get(kind, true),
            Err(ClipboardError::ContentNotAvailable)
        ));
        assert!(matches!(
            backend.get(kind, false),
            Err(ClipboardError::ConversionFailed)
        ));
        assert_eq!(backend.fallback_text(kind).unwrap(), "previous selection");
        peer.join().unwrap();
    }

    #[test]
    fn an_accepted_write_has_a_deadline_until_the_worker_completes_it() {
        let worker = ClipboardWorker::default();
        assert!(worker.pending_write_deadline().is_none());
        begin_set_selections(
            &worker,
            vec![ClipboardKind::Clipboard],
            "copy".into(),
            Box::new(|_| {}),
        )
        .unwrap();
        assert!(
            worker
                .pending_write_deadline()
                .is_some_and(|at| Instant::now() < at)
        );
        let Request::SetSelections(..) = take_ready(&worker).unwrap() else {
            panic!("expected an accepted write");
        };
        assert!(finish_request(&worker.scheduler).0.is_none());
        assert!(worker.pending_write_deadline().is_none());
    }

    #[test]
    fn a_shorter_queued_write_keeps_the_active_deadline_until_completion() {
        let worker = ClipboardWorker::default();
        let queued_deadline = Instant::now() + Duration::from_secs(60);
        let active_deadline = queued_deadline + REQUEST_TIMEOUT;
        let kind = ClipboardKind::Clipboard;
        let write = |text: &str, deadline| {
            send(
                &worker,
                Request::SetSelections(
                    ClipboardWrite {
                        kinds: vec![kind],
                        text: text.into(),
                        completed: None,
                    },
                    deadline,
                ),
            )
            .unwrap();
        };

        write("active", active_deadline);
        assert!(matches!(
            take_ready(&worker),
            Some(Request::SetSelections(ClipboardWrite { text, .. }, _)) if text == "active"
        ));
        assert_eq!(worker.pending_write_deadline(), Some(active_deadline));

        write("queued", queued_deadline);
        assert_eq!(worker.pending_write_deadline(), Some(active_deadline));
        assert!(matches!(
            finish_request(&worker.scheduler).0,
            Some((Request::SetSelections(ClipboardWrite { text, .. }, _), false)) if text == "queued"
        ));
        assert_eq!(worker.pending_write_deadline(), Some(queued_deadline));

        assert!(finish_request(&worker.scheduler).0.is_none());
        assert_eq!(worker.pending_write_deadline(), None);
    }

    #[test]
    fn an_expired_pending_primary_copy_cannot_block_a_read_behind_a_live_write() {
        let worker = ClipboardWorker::default();
        let expired_deadline = Instant::now();
        let active_deadline = expired_deadline + Duration::from_secs(60);
        send(
            &worker,
            Request::SetPrimarySelection("active".into(), active_deadline),
        )
        .unwrap();
        assert!(matches!(
            take_ready(&worker),
            Some(Request::SetPrimarySelection(text, _)) if text == "active"
        ));
        send(
            &worker,
            Request::SetPrimarySelection("superseded".into(), active_deadline + REQUEST_TIMEOUT),
        )
        .unwrap();
        send(
            &worker,
            Request::SetPrimarySelection("expired".into(), expired_deadline),
        )
        .unwrap();
        assert_eq!(worker.pending_write_deadline(), Some(active_deadline));
        let _read =
            begin_get_text_before(&worker, ClipboardKind::Primary, None, true, active_deadline)
                .unwrap();

        let finish = || finish_request(&worker.scheduler).0;
        assert!(matches!(
            finish(),
            Some((Request::SetPrimarySelection(text, _), false)) if text == "expired"
        ));
        assert_eq!(worker.pending_write_deadline(), Some(expired_deadline));
        assert!(matches!(
            finish(),
            Some((Request::GetText(ClipboardKind::Primary, ..), true))
        ));
        assert_eq!(worker.pending_write_deadline(), None);
        assert!(finish().is_none());
    }

    #[test]
    fn a_second_ordered_write_is_queued_ahead_of_a_later_read() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        let mut backend = disconnected_backend(REQUEST_TIMEOUT);
        begin_set_selections(&worker, vec![kind], "first".into(), Box::new(|_| {})).unwrap();
        let Request::SetSelections(ClipboardWrite { text: first, .. }, _) =
            take_ready(&worker).unwrap()
        else {
            panic!("first write")
        };
        begin_set_selections(&worker, vec![kind], "second".into(), Box::new(|_| {})).unwrap();
        assert!(
            begin_set_selections(&worker, vec![kind], "overflow".into(), Box::new(|_| {})).is_err()
        );
        let read = begin_get_text(&worker, kind, None, true).unwrap();

        backend
            .set(kind, &first, Instant::now() + REQUEST_TIMEOUT)
            .unwrap();
        let Some((Request::SetSelections(ClipboardWrite { text: second, .. }, _), _)) =
            finish_request(&worker.scheduler).0
        else {
            panic!("second write")
        };
        backend
            .set(kind, &second, Instant::now() + REQUEST_TIMEOUT)
            .unwrap();
        let Some((Request::GetText(kind, reply, _, _), ordered_after_copy)) =
            finish_request(&worker.scheduler).0
        else {
            panic!("read")
        };
        reply.send(backend.get(kind, ordered_after_copy)).unwrap();
        assert_eq!(read.recv().unwrap().unwrap(), "second");
    }

    #[test]
    fn a_mime_write_waits_behind_a_copy_and_its_paste_sees_the_new_text() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "first".into(), Box::new(|_| {})).unwrap();
        let (written, outcome) = mpsc::channel();
        let write = Operation::Write(vec![(
            crate::mime::TEXT.into(),
            b"second".as_slice().into(),
        )]);
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        assert!(submit_formats(
            &worker,
            kind,
            write,
            deadline,
            Box::new(move |response| written.send(response).unwrap())
        ));
        let read = begin_get_text_before(&worker, kind, None, true, deadline).unwrap();
        let server = run_local_worker(&worker);

        assert!(matches!(
            outcome.recv_timeout(REQUEST_TIMEOUT).unwrap(),
            Response::Written(WriteOutcome::LocalOnly)
        ));
        assert_eq!(receive(read, REQUEST_TIMEOUT).unwrap(), "second");
        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn an_explicit_clipboard_copy_queues_behind_pending_automatic_primary_copies() {
        let worker = ClipboardWorker::default();
        let deadline = Instant::now() + Duration::from_secs(60);
        let primary = |text: &str| {
            send(&worker, Request::SetPrimarySelection(text.into(), deadline)).unwrap();
        };
        primary("active");
        assert!(matches!(
            take_ready(&worker),
            Some(Request::SetPrimarySelection(text, _)) if text == "active"
        ));
        primary("before copy");

        let kind = ClipboardKind::Clipboard;
        let copy_deadline = deadline + REQUEST_TIMEOUT;
        send(
            &worker,
            Request::SetSelections(
                ClipboardWrite {
                    kinds: vec![kind],
                    text: "copy".into(),
                    completed: None,
                },
                copy_deadline,
            ),
        )
        .unwrap();
        assert_eq!(worker.pending_write_deadline(), Some(copy_deadline));
        primary("before paste");
        admit(
            &worker,
            Request::ReadText(kind, Box::new(|_| {}), deadline),
            true,
        )
        .unwrap();
        primary("after paste");

        let finish = || finish_request(&worker.scheduler).0;
        assert!(matches!(
            finish(),
            Some((Request::SetPrimarySelection(text, at), false)) if text == "before copy" && at == deadline
        ));
        assert!(matches!(
            finish(),
            Some((Request::SetSelections(ClipboardWrite { kinds, text, .. }, at), false))
                if kinds == [kind] && text == "copy" && at == copy_deadline
        ));
        assert!(matches!(
            finish(),
            Some((Request::SetPrimarySelection(text, _), false)) if text == "before paste"
        ));
        assert!(matches!(
            finish(),
            Some((Request::ReadText(ClipboardKind::Clipboard, ..), true))
        ));
        assert!(matches!(
            finish(),
            Some((Request::SetPrimarySelection(text, _), false)) if text == "after paste"
        ));
        assert!(finish().is_none());
        assert!(worker.pending_write_deadline().is_none());
    }

    #[test]
    fn a_pending_primary_copy_does_not_hide_an_expired_active_write() {
        let worker = ClipboardWorker::default();
        send(
            &worker,
            Request::SetPrimarySelection("expired".into(), Instant::now()),
        )
        .unwrap();
        assert!(matches!(
            take_ready(&worker),
            Some(Request::SetPrimarySelection(text, _)) if text == "expired"
        ));
        set_primary_selection(&worker, "pending".into()).unwrap();
        assert_eq!(
            begin_set_selections(
                &worker,
                vec![ClipboardKind::Clipboard],
                "copy".into(),
                Box::new(|_| panic!("a rejected copy must not call back")),
            )
            .unwrap_err(),
            WriteAdmissionError::Busy
        );
        assert!(matches!(
            finish_request(&worker.scheduler).0,
            Some((Request::SetPrimarySelection(text, _), false)) if text == "pending"
        ));
    }

    #[test]
    fn a_paste_waits_for_the_newest_automatic_primary_copy() {
        let worker = ClipboardWorker::default();
        set_primary_selection(&worker, "first".into()).unwrap();
        assert!(
            matches!(take_ready(&worker).unwrap(), Request::SetPrimarySelection(text, _) if text == "first")
        );
        set_primary_selection(&worker, "intermediate".into()).unwrap();
        set_primary_selection(&worker, "newest".into()).unwrap();
        let (send, receive) = mpsc::channel();
        assert!(read_text_async(
            &worker,
            ClipboardKind::Primary,
            Box::new(move |text| send.send(text).unwrap())
        ));
        set_primary_selection(&worker, "later".into()).unwrap();
        let mut backend = disconnected_backend(REQUEST_TIMEOUT);
        let Some((Request::SetPrimarySelection(text, _), _)) = finish_request(&worker.scheduler).0
        else {
            panic!("newest copy must run first");
        };
        backend
            .set(
                ClipboardKind::Primary,
                &text,
                Instant::now() + REQUEST_TIMEOUT,
            )
            .unwrap();
        let Some((Request::ReadText(kind, callback, _), ordered_after_copy)) =
            finish_request(&worker.scheduler).0
        else {
            panic!("paste must run after the copy");
        };
        callback(backend.get(kind, ordered_after_copy).ok());
        assert_eq!(receive.recv().unwrap().as_deref(), Some("newest"));
        let Some((Request::SetPrimarySelection(text, _), _)) = finish_request(&worker.scheduler).0
        else {
            panic!("the later copy must run after the paste");
        };
        backend
            .set(
                ClipboardKind::Primary,
                &text,
                Instant::now() + REQUEST_TIMEOUT,
            )
            .unwrap();
        assert_eq!(backend.get(ClipboardKind::Primary, false).unwrap(), "later");
    }

    #[test]
    fn a_failed_copy_only_invalidates_the_paste_ordered_behind_that_selection() {
        // The backend can see new data even though the prior copy failed.
        for (kind, other) in [
            (ClipboardKind::Primary, ClipboardKind::Clipboard),
            (ClipboardKind::Clipboard, ClipboardKind::Primary),
        ] {
            let mut backend = disconnected_backend(REQUEST_TIMEOUT);
            backend.fallback[kind.index()] = FallbackText::Local("fresh".into());
            assert!(backend.set(kind, "expired", Instant::now()).is_err());
            assert!(backend.get(kind, true).is_err());
            assert!(backend.get(other, true).is_ok());
            assert_eq!(backend.get(kind, false).unwrap(), "fresh");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_completed_clipboard_failure_does_not_affect_a_paste_waiting_for_primary() {
        let (clipboard, peer) = scripted_test_worker(&[
            (b"\x02\x00copy", b"\x04"),
            (b"\x02\x01selection", b"\x00"),
            (b"\x01\x00", b"\x00external"),
        ]);
        let worker = ClipboardWorker::default();
        let (completed, result) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(
            &worker,
            vec![kind],
            "copy".into(),
            Box::new(move |outcome| {
                completed.send(outcome).unwrap();
                paused.recv_timeout(REQUEST_TIMEOUT).unwrap();
            }),
        )
        .unwrap();
        set_primary_selection(&worker, "selection".into()).unwrap();

        let scheduler = worker.scheduler.clone();
        let backend = WorkerBackend {
            clipboard: Some(PlatformClipboard::Process(clipboard)),
            ..Default::default()
        };
        let server = thread::spawn(move || run(&scheduler, backend));
        assert_eq!(
            result.recv_timeout(REQUEST_TIMEOUT).unwrap(),
            WriteOutcome::Failed
        );
        let paste = begin_get_text(&worker, kind, None, true).unwrap();
        resume.send(()).unwrap();
        assert_eq!(receive(paste, REQUEST_TIMEOUT).unwrap(), "external");
        drop(worker);
        server.join().unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn an_expired_mouse_copy_keeps_the_new_external_selection() {
        let mut backend = disconnected_backend(REQUEST_TIMEOUT);
        let kind = ClipboardKind::Primary;
        backend.fallback[kind.index()] = FallbackText::Local("external selection".into());
        backend.set_primary_before("stale mouse selection", Instant::now());

        assert!(backend.get(kind, true).is_err());
        assert_eq!(backend.get(kind, false).unwrap(), "external selection");
    }

    #[test]
    fn a_worker_without_a_system_backend_reports_a_local_copy() {
        let mut backend = disconnected_backend(REQUEST_TIMEOUT);
        assert_eq!(
            backend
                .set(
                    ClipboardKind::Clipboard,
                    "draft",
                    Instant::now() + REQUEST_TIMEOUT
                )
                .unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(
            backend.get(ClipboardKind::Clipboard, false).unwrap(),
            "draft"
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn local_primary_copy_and_paste_do_not_connect_to_the_system_clipboard() {
        let mut backend = WorkerBackend::default();
        assert_eq!(
            backend
                .set(
                    ClipboardKind::Primary,
                    "primary",
                    Instant::now() + REQUEST_TIMEOUT
                )
                .unwrap(),
            WriteOutcome::LocalOnly
        );
        assert_eq!(
            backend.get(ClipboardKind::Primary, false).unwrap(),
            "primary"
        );
        assert!(backend.clipboard.is_none());
        assert!(backend.retry_at.is_none());
    }

    #[test]
    fn stalled_read_times_out_without_queueing_later_requests() {
        let worker = ClipboardWorker::default();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        send(
            &worker,
            Request::GetText(
                ClipboardKind::Clipboard,
                reply_tx,
                None,
                Instant::now() + REQUEST_TIMEOUT,
            ),
        )
        .unwrap();
        let Request::GetText(_, stalled_reply, _, _) = take_ready(&worker).unwrap() else {
            panic!("expected text request");
        };

        assert_eq!(
            receive(reply_rx, Duration::from_millis(10)).unwrap_err(),
            "clipboard request timed out"
        );
        assert_eq!(
            get_text(&worker, ClipboardKind::Primary).unwrap_err(),
            "previous clipboard request is still running"
        );
        assert_eq!(
            set_text(&worker, ClipboardKind::Clipboard, "new copy").unwrap_err(),
            "previous clipboard request is still running"
        );
        assert!(take_ready(&worker).is_none());

        // A late reply must neither block the worker nor become the next paste.
        complete(&worker.scheduler, stalled_reply, Ok("stale text".into()));
        let scheduler = worker.scheduler.clone();
        let server = thread::spawn(move || {
            let Request::GetText(kind, reply, _, _) = scheduler.wait_for_request().unwrap() else {
                panic!("expected text request");
            };
            assert_eq!(kind, ClipboardKind::Primary);
            complete(&scheduler, reply, Ok("current selection".into()));
        });
        assert_eq!(
            get_text(&worker, ClipboardKind::Primary).unwrap(),
            "current selection"
        );
        server.join().unwrap();
    }

    #[test]
    fn completed_write_is_followed_by_a_fresh_read() {
        let worker = ClipboardWorker::default();
        let scheduler = worker.scheduler.clone();
        let server = thread::spawn(move || {
            let Request::SetText(kind, text, reply, _) = scheduler.wait_for_request().unwrap()
            else {
                panic!("expected write request");
            };
            assert_eq!(kind, ClipboardKind::Clipboard);
            assert_eq!(text, "copied text");
            complete(&scheduler, reply, Ok(()));
            let Request::GetText(kind, reply, _, _) = scheduler.wait_for_request().unwrap() else {
                panic!("expected text request");
            };
            assert_eq!(kind, ClipboardKind::Clipboard);
            complete(
                &scheduler,
                reply,
                Ok("changed by another application".into()),
            );
        });
        set_text(&worker, ClipboardKind::Clipboard, "copied text").unwrap();
        assert_eq!(
            get_text(&worker, ClipboardKind::Clipboard).unwrap(),
            "changed by another application"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_synchronous_copy_cannot_start_after_the_caller_times_out() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        assert_eq!(
            set_text(&worker, kind, "expired").unwrap_err(),
            "clipboard request timed out"
        );

        let mut backend = disconnected_backend(RECONNECT_INTERVAL);
        backend.fallback[kind.index()] = FallbackText::Local("previous".into());
        let scheduler = worker.scheduler.clone();
        let (wake, ready) = mpsc::channel();
        let completion = execute_request(
            &mut backend,
            &scheduler,
            take_ready(&worker).unwrap(),
            false,
        );
        assert!(finish_request(&scheduler).0.is_none());
        completion.run();
        let read = begin_get_text(
            &worker,
            kind,
            Some(Box::new(move || wake.send(()).unwrap())),
            false,
        )
        .unwrap();
        let thread = thread::spawn(move || run(&scheduler, backend));
        ready.recv_timeout(REQUEST_TIMEOUT).unwrap();
        assert_eq!(receive(read, REQUEST_TIMEOUT).unwrap(), "previous");
        assert_eq!(get_text(&worker, kind).unwrap(), "previous");
        drop(worker);
        thread.join().unwrap();
    }

    #[test]
    fn asynchronous_read_waits_for_a_write_without_being_overtaken() {
        let worker = ClipboardWorker::default();
        begin_set_selections(
            &worker,
            vec![ClipboardKind::Clipboard],
            "copied text".into(),
            Box::new(|_| {}),
        )
        .unwrap();
        let read = begin_get_text(&worker, ClipboardKind::Clipboard, None, true).unwrap();
        assert!(matches!(read.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let Request::SetSelections(ClipboardWrite { text: written, .. }, _) =
            take_ready(&worker).unwrap()
        else {
            panic!("expected write request");
        };
        let Some((Request::GetText(kind, reply, _, _), true)) = finish_request(&worker.scheduler).0
        else {
            panic!("expected the deferred read");
        };
        assert_eq!(kind, ClipboardKind::Clipboard);
        assert!(
            begin_set_selections(&worker, vec![kind], "later copy".into(), Box::new(|_| {}),)
                .is_err()
        );
        complete(&worker.scheduler, reply, Ok(written));
        assert_eq!(
            read.recv_timeout(REQUEST_TIMEOUT).unwrap().unwrap(),
            "copied text"
        );
        assert!(matches!(
            read.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn kitty_paste_waits_for_copy_and_keeps_the_local_result() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "copied text".into(), Box::new(|_| {})).unwrap();
        let (send, receive) = mpsc::channel();
        assert!(paste_formats(
            &worker,
            kind,
            PasteScope::Text,
            Instant::now() + REQUEST_TIMEOUT,
            Box::new(move |paste| send.send(paste).unwrap())
        ));
        let Request::SetSelections(write, _) = take_ready(&worker).unwrap() else {
            panic!("expected copy")
        };
        assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let Some((Request::Paste(selected, scope, callback, deadline), true)) =
            finish_request(&worker.scheduler).0
        else {
            panic!("expected deferred paste")
        };
        let mut backend = WorkerBackend::default();
        backend.fallback[kind.index()] = FallbackText::Local(write.text);
        backend.write_outcomes[kind.index()] = Some(WriteOutcome::LocalOnly);
        callback(backend.paste(selected, scope, true, deadline));
        let paste = receive.recv().unwrap().unwrap();
        assert_eq!(&*paste.names, b"text/plain");
        assert_eq!(&*paste.parts[0].1, b"copied text");
        backend.write_outcomes[kind.index()] = Some(WriteOutcome::Failed);
        assert!(
            backend
                .paste(kind, PasteScope::Text, true, deadline)
                .is_none()
        );
    }

    #[test]
    fn local_paste_callback_waits_for_the_copy() {
        let worker = ClipboardWorker::default();
        let kind = ClipboardKind::Clipboard;
        begin_set_selections(&worker, vec![kind], "copied text".into(), Box::new(|_| {})).unwrap();
        let (send, receive) = mpsc::channel();
        assert!(read_text_async(
            &worker,
            kind,
            Box::new(move |text| send.send(text).unwrap())
        ));
        let Request::SetSelections(ClipboardWrite { text: written, .. }, _) =
            take_ready(&worker).unwrap()
        else {
            panic!("expected the copy first");
        };
        assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let Some((Request::ReadText(selected, callback, _), true)) =
            finish_request(&worker.scheduler).0
        else {
            panic!("expected a pending paste");
        };
        assert_eq!(selected, kind);
        callback(Some(written));
        assert_eq!(receive.recv().unwrap().as_deref(), Some("copied text"));
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn backend_failure_leaves_worker_available() {
        let worker = ClipboardWorker::default();
        let scheduler = worker.scheduler.clone();
        let server = thread::spawn(move || {
            let mut backend = disconnected_backend(RECONNECT_INTERVAL);
            backend.fallback[ClipboardKind::Clipboard.index()] =
                FallbackText::Local("text only".into());
            run(&scheduler, backend);
        });
        assert_eq!(
            get_image(&worker).err().unwrap(),
            ClipboardError::ContentNotAvailable.to_string()
        );
        assert_eq!(
            get_text(&worker, ClipboardKind::Clipboard).unwrap(),
            "text only"
        );
        drop(worker);
        server.join().unwrap();
    }

    #[test]
    fn stopped_worker_returns_an_error() {
        let worker = ClipboardWorker::default();
        drop(WorkerExit(&worker.scheduler));
        assert_eq!(
            get_text(&worker, ClipboardKind::Clipboard).unwrap_err(),
            "clipboard worker stopped"
        );
    }
}

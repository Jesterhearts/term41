use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::mpsc;
#[cfg(all(test, target_os = "linux"))]
use std::time::Duration;
use std::time::Instant;

use crate::ClipboardError;
use crate::ClipboardImage;
use crate::ClipboardKind;
use crate::mime::Formats;
use crate::mime::Operation;
use crate::subprocess::ChildScope;
use crate::subprocess::WorkerChildren;
use crate::subprocess::close_clipboard_helpers;
use crate::subprocess::kill_and_reap;
use crate::subprocess::prepare_platform_worker;
use crate::subprocess::stop_children;
mod formats;
mod native;
mod wire;

#[cfg(any(target_os = "macos", windows))]
pub(super) use native::encoded_image;
pub(super) use native::native_formats;
pub(super) use native::native_get;
pub(super) use native::native_image;
pub(super) use native::native_set;
pub(super) use native::open_native;
pub use native::run_platform_worker;
use wire::*;

#[cfg(windows)]
mod windows;
use crate::WORKER_ARG;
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

pub(crate) struct ProcessClipboard {
    child: Arc<WorkerChild>,
    failed: bool,
}

impl ProcessClipboard {
    pub(crate) fn open(
        executable: &Path,
        deadline: Instant,
    ) -> Result<Self, ClipboardError> {
        Self::open_command(Command::new(executable).arg(WORKER_ARG), deadline)
    }

    fn open_command(
        command: &mut Command,
        deadline: Instant,
    ) -> Result<Self, ClipboardError> {
        if CHILDREN.is_closed() {
            return Err(ClipboardError::backend("Clipboard worker is shutting down"));
        }
        let child = start_child(command, deadline)?;
        Self::connect(&CHILDREN, child, deadline)
    }

    fn connect(
        registry: &WorkerChildren<WorkerChild>,
        mut child: Child,
        deadline: Instant,
    ) -> Result<Self, ClipboardError> {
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
            return Err(ClipboardError::backend("Clipboard worker is shutting down"));
        }
        std::thread::Builder::new()
            .name("clipboard-transport".into())
            .spawn(move || run_transport(input, output, requests))
            .map_err(ClipboardError::backend)?;
        clipboard.exchange_before(vec![PING], deadline)?;
        Ok(clipboard)
    }

    pub(crate) fn formats(
        &mut self,
        kind: ClipboardKind,
        operation: Operation,
        deadline: Instant,
    ) -> Result<Formats, ClipboardError> {
        let response = self.exchange_before(encode_operation(kind, operation), deadline)?;
        decode(&response.payload)
    }

    pub(crate) fn get(
        &mut self,
        kind: ClipboardKind,
        deadline: Instant,
    ) -> Result<String, ClipboardError> {
        let frame = self.exchange_before(vec![READ_TEXT, encode_selection(kind)], deadline)?;
        String::from_utf8(frame.payload).map_err(ClipboardError::backend)
    }

    pub(crate) fn set(
        &mut self,
        kind: ClipboardKind,
        text: &str,
        deadline: Instant,
    ) -> Result<(), ClipboardError> {
        if text.len() > TEXT_FRAME_LIMIT - 2 {
            return Err(ClipboardError::backend("Clipboard text is too large"));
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
    ) -> Result<Vec<u8>, ClipboardError> {
        self.exchange_before(vec![READ_ENCODED_IMAGE], deadline)
            .map(|frame| frame.payload)
    }

    pub(crate) fn get_image(
        &mut self,
        deadline: Instant,
    ) -> Result<ClipboardImage, ClipboardError> {
        let frame = self.exchange_before(vec![READ_IMAGE], deadline)?;
        let (width, height) = frame
            .dimensions
            .ok_or_else(|| ClipboardError::backend("Missing clipboard image dimensions"))?;
        let rgba = frame.payload;
        if (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            != Some(rgba.len())
        {
            return Err(ClipboardError::backend(
                "Invalid clipboard image dimensions",
            ));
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
    ) -> Result<ReplyFrame<Vec<u8>>, ClipboardError> {
        ClipboardError::check_deadline(deadline)?;
        let (reply, result) = mpsc::sync_channel(1);
        self.child
            .exchanges
            .try_send((request, reply, deadline))
            .map_err(|error| {
                self.failed = true;
                ClipboardError::backend(error)
            })?;
        match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(frame)) => {
                let reply = frame.into_result();
                if matches!(
                    reply,
                    Err(ClipboardError::BackendFailed(_) | ClipboardError::TimedOut)
                ) {
                    self.failed = true;
                }
                reply
            }
            Ok(Err(error)) => {
                self.failed = true;
                Err(ClipboardError::backend(error))
            }
            Err(error) => {
                self.failed = true;
                match error {
                    mpsc::RecvTimeoutError::Timeout => Err(ClipboardError::TimedOut),
                    mpsc::RecvTimeoutError::Disconnected => Err(ClipboardError::backend(error)),
                }
            }
        }
    }
}

/// Prepare a clipboard worker command's environment before spawning it.
///
/// Removes inherited `WAYLAND_SOCKET` descriptors and strips inherited
/// `MIMALLOC_*` variables so host-level reservation overrides cannot exceed
/// the clipboard worker's memory ceiling.
pub fn prepare_platform_worker_environment(command: &mut Command) {
    utils41::scrub_allocator_env(command);
    command.env_remove("WAYLAND_SOCKET");
}

fn start_child(
    command: &mut Command,
    deadline: Instant,
) -> Result<Child, ClipboardError> {
    ClipboardError::check_deadline(deadline)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    prepare_platform_worker_environment(command);
    prepare_platform_worker(command);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command.spawn().map_err(ClipboardError::backend)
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
    use super::native::OwnerRequest;
    use super::native::OwnerRequests;
    use super::*;
    use crate::subprocess::assert_child_reaped;

    #[test]
    fn shutdown_closes_the_registry_while_a_platform_worker_is_starting() {
        let registry = Arc::new(WorkerChildren::new());
        let (started, start) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let opener_registry = registry.clone();
        let opener = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let child = start_child(Command::new("/bin/sleep").arg("30"), deadline).unwrap();
            started.send(child.id()).unwrap();
            let _ = paused.recv();
            ProcessClipboard::connect(&opener_registry, child, deadline)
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
            Err(ClipboardError::BackendFailed(description)) if description == "Clipboard worker is shutting down"
        ));
        assert!(completed_before_spawn);
        assert_child_reaped(pid);
    }

    #[test]
    fn unsupported_and_missing_selections_have_distinct_worker_replies() {
        assert_eq!(error_reply(ClipboardError::NotSupported).status, 6);
        assert_eq!(error_reply(ClipboardError::ContentNotAvailable).status, 1);
    }

    #[cfg(feature = "wayland-data-control")]
    #[test]
    fn wayland_initialization_leaves_the_inherited_socket_untouched() {
        use std::net::Shutdown;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixListener;
        use std::os::unix::net::UnixStream;
        use std::process::ExitCode;

        const ROLE: &str = "TERM41_TEST_WAYLAND_ROLE";
        const TEST_ARGS: [&str; 2] = [
            "--exact",
            "worker_process::tests::wayland_initialization_leaves_the_inherited_socket_untouched",
        ];
        let executable = std::env::current_exe().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        match std::env::var(ROLE).as_deref() {
            Ok("worker") => {
                // The named display closes the connection during startup.
                let exit = run_platform_worker(&[WORKER_ARG.into()]);
                assert_eq!(exit, Some(ExitCode::FAILURE));
                assert_eq!(std::env::var_os("WAYLAND_SOCKET"), None);
            }
            Ok("broker") => {
                let inherited = std::env::var_os("WAYLAND_SOCKET").unwrap();
                assert!(matches!(open_native(), Err(ClipboardError::NotSupported)));
                assert_eq!(std::env::var_os("WAYLAND_SOCKET"), Some(inherited.clone()));

                let mut worker = start_child(
                    Command::new(&executable)
                        .args(TEST_ARGS)
                        .env(ROLE, "worker"),
                    deadline,
                )
                .unwrap();
                let owner = worker.stdin.take().unwrap();
                let output = worker.wait_with_output().unwrap();
                drop(owner);
                assert!(output.status.success(), "{output:?}");
                assert_eq!(std::env::var_os("WAYLAND_SOCKET"), Some(inherited));
            }
            Err(_) => {
                let path = std::env::temp_dir()
                    .join(format!("clip41-wayland-{}.sock", std::process::id()));
                let listener = UnixListener::bind(&path).unwrap();
                listener.set_nonblocking(true).unwrap();
                let (mut peer, inherited) = UnixStream::pair().unwrap();
                // If a backend uses this socket, its handshake gets EOF.
                peer.shutdown(Shutdown::Write).unwrap();
                // Pass the socket to the broker as descriptor 3.
                let mut broker = Command::new("/bin/sh")
                    .args(["-c", "exec 3<&0 </dev/null; exec \"$@\"", "clip41-test"])
                    .arg(executable)
                    .args(TEST_ARGS)
                    .env(ROLE, "broker")
                    .env("WAYLAND_DISPLAY", &path)
                    .env("WAYLAND_SOCKET", "3")
                    .env_remove("DISPLAY")
                    .stdin(OwnedFd::from(inherited))
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut used_named_socket = false;
                while broker.try_wait().unwrap().is_none() && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((client, _)) => {
                            used_named_socket = true;
                            drop(client);
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => panic!("Wayland listener failed: {error}"),
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::fs::remove_file(path).unwrap();
                if broker.try_wait().unwrap().is_none() {
                    broker.kill().unwrap();
                    broker.wait().unwrap();
                    panic!("Wayland initialization did not finish");
                }
                let output = broker.wait_with_output().unwrap();
                peer.set_nonblocking(true).unwrap();
                assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
                assert!(output.status.success(), "{output:?}");
                assert!(
                    used_named_socket,
                    "worker never connected to WAYLAND_DISPLAY"
                );
            }
            Ok(role) => panic!("unexpected test role: {role}"),
        }
    }

    #[test]
    fn owner_loss_stops_a_worker_blocked_in_its_backend() {
        use std::time::SystemTime;

        const READY_FILE: &str = "TERM41_TEST_CLIPBOARD_BLOCKED_BACKEND";
        if let Some(path) = std::env::var_os(READY_FILE) {
            let owner = OwnerRequests::start().unwrap();
            owner.mark_initialized();
            assert!(
                matches!(owner.receive(), Some(OwnerRequest::Execute(request)) if request == [PING])
            );
            std::fs::write(path, []).unwrap();
            loop {
                std::thread::park();
            }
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
        assert!(matches!(error, ClipboardError::TooLarge));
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
            matches!(&error, ClipboardError::BackendFailed(description) if description == "lost"),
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

#[cfg(test)]
mod env_tests {
    use std::ffi::OsStr;
    use std::time::Duration;

    use super::*;

    #[test]
    fn start_child_strips_inherited_mimalloc_overrides() {
        const ROLE: &str = "TERM41_TEST_MIMALLOC_ENV_ROLE";
        const TEST_ARGS: [&str; 2] = [
            "--exact",
            "worker_process::env_tests::start_child_strips_inherited_mimalloc_overrides",
        ];
        let executable = std::env::current_exe().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        match std::env::var(ROLE).as_deref() {
            Ok("worker") => {
                assert_eq!(std::env::var_os("MIMALLOC_ARENA_RESERVE"), None);
                assert_eq!(std::env::var_os("mimalloc_reserve_os_memory"), None);
                assert_eq!(
                    std::env::var_os("TERM41_KEEP_ENV").as_deref(),
                    Some(OsStr::new("yes"))
                );
            }
            Ok("broker") => {
                assert_eq!(
                    std::env::var_os("MIMALLOC_ARENA_RESERVE").as_deref(),
                    Some(OsStr::new("2G"))
                );
                assert_eq!(
                    std::env::var_os("mimalloc_reserve_os_memory").as_deref(),
                    Some(OsStr::new("1G"))
                );
                let worker = start_child(
                    Command::new(&executable)
                        .args(TEST_ARGS)
                        .env(ROLE, "worker"),
                    deadline,
                )
                .unwrap();
                let output = worker.wait_with_output().unwrap();
                assert!(output.status.success(), "{output:?}");
            }
            Err(_) => {
                let output = Command::new(&executable)
                    .args(TEST_ARGS)
                    .env(ROLE, "broker")
                    .env("MIMALLOC_ARENA_RESERVE", "2G")
                    .env("mimalloc_reserve_os_memory", "1G")
                    .env("TERM41_KEEP_ENV", "yes")
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
            }
            Ok(role) => panic!("unexpected test role: {role}"),
        }
    }
}

//! Child process ownership, bounded output, and cleanup.

use std::process::Child;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

#[cfg(target_os = "linux")]
pub(super) const RAW_CLIPBOARD_HELPER_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) fn prepare_platform_worker(_command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;

        // When a native call times out, stop any xclip helper it started too.
        _command.process_group(0);
    }
}

#[derive(Clone, Copy)]
pub(super) enum ChildScope {
    PlatformWorker,
    #[cfg(target_os = "linux")]
    Helper,
}

pub(super) struct WorkerChildren<T> {
    children: Mutex<Option<Vec<Weak<T>>>>,
}

impl<T> WorkerChildren<T> {
    pub(super) const fn new() -> Self {
        Self {
            children: Mutex::new(Some(Vec::new())),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.children.lock().unwrap().is_none()
    }

    // Spawn can stall before producing a child. The caller must reap a child
    // if shutdown closed the registry while that spawn was in progress.
    pub(super) fn register(
        &self,
        child: &Arc<T>,
    ) -> bool {
        let mut registry = self.children.lock().unwrap();
        let Some(children) = registry.as_mut() else {
            return false;
        };
        children.retain(|child| child.strong_count() != 0);
        children.push(Arc::downgrade(child));
        true
    }

    pub(super) fn close(&self) -> Vec<Arc<T>> {
        let children = self.children.lock().unwrap().take().unwrap_or_default();
        children.iter().filter_map(Weak::upgrade).collect()
    }
}

fn wait_for_next_poll(deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(5).min(remaining));
    true
}

pub(super) fn stop_children(
    mut platform_children: Vec<Child>,
    mut raw_children: Vec<Child>,
    deadline: Instant,
) {
    for child in &mut raw_children {
        let _ = child.kill();
    }
    loop {
        platform_children.retain_mut(child_still_running);
        raw_children.retain_mut(child_still_running);
        if platform_children.is_empty() && raw_children.is_empty() {
            return;
        }
        if !wait_for_next_poll(deadline) {
            break;
        }
    }
    for child in &mut platform_children {
        kill_child(child, ChildScope::PlatformWorker);
    }
    raw_children.extend(platform_children);
    reap_children(raw_children);
}

fn reap_children(mut children: Vec<Child>) {
    children.retain_mut(child_still_running);
    if !children.is_empty() {
        // A child can take longer to exit after a kill, for example if it is
        // waiting in the kernel. The application can exit while we reap it.
        let _ = std::thread::Builder::new()
            .name("clipboard-reaper".into())
            .spawn(move || {
                for mut child in children {
                    let _ = child.wait();
                }
            });
    }
}

fn child_still_running(child: &mut Child) -> bool {
    !matches!(child.try_wait(), Ok(Some(_)))
}

fn kill_child(
    child: &mut Child,
    _scope: ChildScope,
) {
    #[cfg(target_os = "linux")]
    if matches!(_scope, ChildScope::PlatformWorker) {
        let group = rustix::process::Pid::from_child(child);
        if rustix::process::kill_process_group(group, rustix::process::Signal::KILL).is_ok() {
            return;
        }
    }
    let _ = child.kill();
}

pub(super) fn kill_and_reap(
    mut child: Child,
    scope: ChildScope,
) {
    kill_child(&mut child, scope);
    reap_children(vec![child]);
}

#[cfg(target_os = "linux")]
fn wait_for_helper(
    child: &Mutex<Option<Child>>,
    deadline: Instant,
) -> Option<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.lock().unwrap().as_mut()?.try_wait().ok()? {
            return Some(status);
        }
        if !wait_for_next_poll(deadline) {
            return None;
        }
    }
}

pub(super) fn close_clipboard_helpers() -> Vec<Child> {
    #[cfg(target_os = "linux")]
    return raw_children::close();
    #[cfg(not(target_os = "linux"))]
    Vec::new()
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RawClipboardRead {
    Bytes(Vec<u8>),
    NoData,
    Unavailable,
}

#[cfg(target_os = "linux")]
fn wayland_clipboard_declined(stderr: &[u8]) -> bool {
    stderr.split(|&byte| byte == b'\n').any(|line| {
        matches!(
            line,
            b"Nothing is copied" | b"No selection" | b"No suitable type of content copied"
        ) || line.starts_with(b"Clipboard content is not available as requested type ")
    })
}

#[cfg(target_os = "linux")]
pub(super) fn bounded_clipboard_output(command: &mut std::process::Command) -> RawClipboardRead {
    use std::fs::File;
    use std::io::ErrorKind;
    use std::io::Read;
    use std::os::fd::OwnedFd;

    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;
    use rustix::event::poll;
    use rustix::fs::OFlags;
    use rustix::fs::fcntl_getfl;
    use rustix::fs::fcntl_setfl;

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
        let status = wait_for_helper(&child, deadline)?;
        if status.success() && !bytes.is_empty() {
            Some(RawClipboardRead::Bytes(bytes))
        } else if status.success()
            || (status.code() == Some(1) && wayland_clipboard_declined(&diagnostic))
        {
            Some(RawClipboardRead::NoData)
        } else {
            None
        }
    })();
    raw_children::reap(&child);
    result.unwrap_or(RawClipboardRead::Unavailable)
}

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

    use super::ChildScope;
    use super::WorkerChildren;
    use super::kill_and_reap;

    type RawChild = Arc<Mutex<Option<Child>>>;
    // Each process owns its own helper registry, including the IPC worker.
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
            kill_and_reap(child, ChildScope::Helper);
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
        super::assert_child_reaped(pid);
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn assert_child_reaped(pid: u32) {
    let path = std::path::PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "clipboard child {pid} was not reaped"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

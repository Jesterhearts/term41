//! Child process ownership, shutdown, and exit notification.

use std::io;
#[cfg(unix)]
use std::process::Child as PlatformChild;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[cfg(target_os = "linux")]
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;

#[cfg(windows)]
use crate::windows::Process as PlatformChild;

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

static LIVE_CHILD_WATCHERS: AtomicUsize = AtomicUsize::new(0);

/// Whether a PTY child watcher still owns process cleanup.
pub fn child_cleanup_pending() -> bool {
    LIVE_CHILD_WATCHERS.load(Ordering::Acquire) != 0
}

pub(super) struct ChildWatcherLifetime;

impl ChildWatcherLifetime {
    pub(super) fn new() -> Self {
        LIVE_CHILD_WATCHERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ChildWatcherLifetime {
    fn drop(&mut self) {
        LIVE_CHILD_WATCHERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub(super) struct ChildWatcher {
    stop: AtomicBool,
    cancel: Notify,
}

impl ChildWatcher {
    pub(super) fn spawn(
        runtime: &tokio::runtime::Runtime,
        child: ChildGuard,
        on_exit: impl FnOnce(Option<ExitStatus>) + Send + 'static,
    ) -> Arc<Self> {
        let watcher = Arc::new(Self::default());
        let task = watcher.clone();
        let lifetime = ChildWatcherLifetime::new();
        runtime.spawn(async move {
            let _lifetime = lifetime;
            let status = watch_child(child, &task.stop, &task.cancel).await;
            on_exit(status);
        });
        watcher
    }

    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.cancel.notify_one();
    }
}

pub(super) struct ChildGuard {
    child: PlatformChild,
    reaped: bool,
}

impl ChildGuard {
    pub(super) fn new(child: PlatformChild) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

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

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::sync::mpsc;
    #[cfg(windows)]
    use std::thread;
    #[cfg(windows)]
    use std::time::Instant;

    use super::*;
    #[cfg(windows)]
    use crate::LaunchCommand;
    #[cfg(windows)]
    use crate::PlatformMaster;
    #[cfg(windows)]
    use crate::TEST_TIMEOUT;
    #[cfg(windows)]
    use crate::WindowsCommand;
    use crate::pty_size;
    use crate::test_support::TEST_GEOMETRY;
    #[cfg(unix)]
    use crate::unix;
    #[cfg(windows)]
    use crate::windows;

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
            let child = ChildGuard::new(process);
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
}

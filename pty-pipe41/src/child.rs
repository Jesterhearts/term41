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
use tokio::sync::oneshot;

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

enum PollExit {
    Exited(ExitStatus),
    Running,
    Interrupted,
    Failed,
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

    fn poll_exit(&mut self) -> PollExit {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reaped = true;
                #[cfg(unix)]
                let status = ExitStatus::from(status);
                PollExit::Exited(status)
            }
            Ok(None) => PollExit::Running,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => PollExit::Interrupted,
            Err(error) => {
                // An external SIGCHLD handler can already have reaped the
                // child. Do not signal after losing ownership of its PID.
                self.reaped = true;
                debug!("Could not wait for PTY child: {error}");
                PollExit::Failed
            }
        }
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
        match child.poll_exit() {
            PollExit::Exited(status) => return Some(status),
            PollExit::Running => {}
            PollExit::Interrupted => continue,
            PollExit::Failed => return None,
        }
        if stop.load(Ordering::Acquire) {
            #[cfg(unix)]
            child.signal(libc::SIGHUP);
            #[cfg(not(unix))]
            let _ = child.child.kill();
            let deadline = std::time::Instant::now() + Duration::from_millis(250);
            while std::time::Instant::now() < deadline {
                match child.poll_exit() {
                    PollExit::Exited(status) => return Some(status),
                    PollExit::Running => tokio::time::sleep(poll_interval).await,
                    PollExit::Interrupted => {}
                    PollExit::Failed => return None,
                }
            }
            // A forced shutdown can block in waitpid or ConPTY cleanup.
            // Keep the watcher alive until the blocking worker reaps it.
            finish_child_cleanup(child, poll_interval).await;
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

async fn finish_child_cleanup(
    child: ChildGuard,
    poll_interval: Duration,
) {
    let (finished, done) = oneshot::channel();
    let Err((error, mut child)) = runtime41::spawn_blocking_owned(child, move |child| {
        drop(child);
        let _ = finished.send(());
    }) else {
        let _ = done.await;
        return;
    };

    debug!("Could not start PTY child cleanup worker: {error}");
    // Retain the child and use nonblocking waits when no worker can start.
    #[cfg(unix)]
    child.signal(libc::SIGKILL);
    #[cfg(windows)]
    child.child.start_rollback();
    #[cfg(windows)]
    let deadline = std::time::Instant::now() + Duration::from_millis(250);
    loop {
        match child.poll_exit() {
            PollExit::Exited(_) | PollExit::Failed => return,
            PollExit::Running | PollExit::Interrupted => {}
        }
        #[cfg(windows)]
        if std::time::Instant::now() >= deadline {
            debug!("PTY process {} did not finish during cleanup", child.id());
            // Termination and console close have already been requested.
            child.reaped = true;
            return;
        }
        tokio::time::sleep(poll_interval).await;
    }
}

#[cfg(target_os = "linux")]
fn child_exit_poll(child: &ChildGuard) -> Option<AsyncFd<std::os::fd::OwnedFd>> {
    use rustix::process::Pid;
    use rustix::process::PidfdFlags;
    use rustix::process::pidfd_open;

    // The child has not been reaped. Older kernels and restricted environments
    // may reject pidfd_open, in which case the watcher uses timed waits.
    let exit = pidfd_open(Pid::from_child(&child.child), PidfdFlags::empty()).ok()?;
    // SAFETY: The owned pidfd stays open and unchanged until deregistration.
    unsafe { AsyncFd::register_with_interest(exit, tokio::io::Interest::READABLE) }.ok()
}

#[cfg(test)]
mod tests {
    #[cfg(any(windows, target_os = "linux"))]
    use std::sync::mpsc;
    #[cfg(any(windows, target_os = "linux"))]
    use std::thread;
    #[cfg(any(windows, target_os = "linux"))]
    use std::time::Instant;

    use super::*;
    #[cfg(windows)]
    use crate::LaunchCommand;
    #[cfg(windows)]
    use crate::PlatformMaster;
    #[cfg(any(windows, target_os = "linux"))]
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

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_reports_exit_without_a_pidfd() {
        use std::io::Write;

        use rustix::process::Resource;
        use rustix::process::getrlimit;
        use rustix::process::setrlimit;

        const CHILD: &str = "TERM41_TEST_PTY_NO_PIDFD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "child::tests::watcher_reports_exit_without_a_pidfd",
                ])
                .env(CHILD, "1")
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

        let runtime = runtime41::io_runtime().unwrap();
        let (mut master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "read -r line; exit 37"]);
        let child = ChildGuard::new(unix::spawn(command, slave, None).unwrap());
        // Existing descriptors keep working, but pidfd_open cannot allocate
        // one.
        let mut limit = getrlimit(Resource::Nofile);
        limit.current = Some(0);
        setrlimit(Resource::Nofile, limit).unwrap();

        runtime.block_on(async {
            assert!(child_exit_poll(&child).is_none());
            let stop = AtomicBool::new(false);
            let cancel = Notify::new();
            let (status, ()) = tokio::join!(
                biased;
                tokio::time::timeout(TEST_TIMEOUT, watch_child(child, &stop, &cancel)),
                async { master.write_all(b"go\n").unwrap() },
            );
            assert_eq!(status.unwrap().unwrap().exit_code(), 37);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn forced_shutdown_reaps_child_when_a_worker_cannot_start() {
        const TEST: &str = "child::tests::forced_shutdown_reaps_child_when_a_worker_cannot_start";
        const CHILD: &str = "TERM41_TEST_PTY_THREAD_LIMIT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            check_forced_shutdown_under_thread_limit();
            return;
        }

        // Keep the runtime and process limit isolated from concurrent tests.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.stderr.is_empty() {
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
        }
    }

    #[cfg(target_os = "linux")]
    fn check_forced_shutdown_under_thread_limit() {
        let runtime = runtime41::io_runtime().unwrap();
        let (_master, slave) = unix::open(pty_size(TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "kill -STOP $$; exec sleep 30"]);
        let mut child = ChildGuard::new(unix::spawn(command, slave, None).unwrap());
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        // Wait for the stop so SIGHUP cannot end the child before forced
        // cleanup.
        let mut status = 0;
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            // SAFETY: The guard owns this child and status is writable.
            match unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) } {
                0 => {
                    assert!(Instant::now() < deadline, "PTY child did not stop");
                    thread::sleep(Duration::from_millis(1));
                }
                result => {
                    assert_eq!(result, pid);
                    child.reaped = !libc::WIFSTOPPED(status);
                    assert!(!child.reaped, "PTY child exited before it stopped");
                    break;
                }
            }
        }

        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: Both calls use a live rlimit value with the required access.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) },
            0
        );
        limit.rlim_cur = 0;
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &limit) }, 0);
        match thread::Builder::new().spawn(|| {}) {
            Ok(thread) => {
                thread.join().unwrap();
                eprintln!("Skipping: the OS does not enforce RLIMIT_NPROC for this process");
                return;
            }
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
        }

        let (finished, result) = mpsc::channel();
        let watcher = ChildWatcher::spawn(runtime, child, move |status| {
            finished.send(status).unwrap();
        });
        assert!(child_cleanup_pending());
        watcher.stop();
        assert!(result.recv_timeout(TEST_TIMEOUT).unwrap().is_none());
        // SAFETY: WNOHANG avoids blocking and status is writable.
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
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

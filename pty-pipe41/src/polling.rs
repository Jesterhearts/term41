use std::io;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use portable_pty::Child;
use portable_pty::MasterPty;
use rustix::fs;
use rustix::io::Errno;
use rustix::process;

use crate::ChildEnvironment;
use crate::ExitStatus;
use crate::StartedPty;
use crate::prepare_pty;
use crate::pty_size;

/// A Linux PTY with nonblocking input and output and a pollable child handle.
/// The worker that owns it also owns the direct child's wait.
pub struct PollingPty {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    child_fd: OwnedFd,
    _hooks: Option<hooks41::InstalledHooks>,
}

impl PollingPty {
    /// Start a pane without a blocking pump or watcher. Requires Linux pidfds.
    pub fn spawn(
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        term_features: Option<String>,
        command: Option<Vec<String>>,
        shell_hooks: bool,
        cwd: Option<PathBuf>,
        environment: Option<ChildEnvironment>,
    ) -> io::Result<Self> {
        let prepared = prepare_pty(
            pty_size(cols, rows, cell_width, cell_height),
            term_features,
            command,
            shell_hooks,
            cwd,
            environment,
        )?;
        let fd = master_fd(prepared.pair.master.as_ref())?;
        fs::fcntl_setfl(fd, fs::fcntl_getfl(fd)? | fs::OFlags::NONBLOCK)?;
        // Fail before launching the user's program if pidfd_open is
        // unavailable.
        drop(process::pidfd_open(
            process::getpid(),
            process::PidfdFlags::empty(),
        )?);

        let StartedPty {
            master,
            mut child,
            hooks,
        } = prepared.start()?;
        match open_child_fd(child.as_ref()) {
            Ok(child_fd) => Ok(Self {
                master,
                child,
                child_fd,
                _hooks: hooks,
            }),
            Err(error) => {
                if child.kill().is_ok() {
                    let _ = child.wait();
                } else {
                    let _ = child.try_wait();
                }
                Err(error)
            }
        }
    }

    /// Becomes readable when the direct child exits.
    pub fn child_fd(&self) -> BorrowedFd<'_> {
        self.child_fd.as_fd()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        loop {
            match self.child.try_wait() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
    }

    /// Terminate the direct child. This does not signal descendants.
    pub fn terminate(&self) -> io::Result<()> {
        match process::pidfd_send_signal(&self.child_fd, process::Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Reap the direct child, terminating it first if it is still running.
    pub fn terminate_and_wait(&mut self) -> io::Result<ExitStatus> {
        if let Ok(Some(status)) = self.try_wait() {
            return Ok(status);
        }
        self.terminate()?;
        self.child.wait()
    }
}

impl AsFd for PollingPty {
    fn as_fd(&self) -> BorrowedFd<'_> {
        master_fd(self.master.as_ref()).expect("validated Linux PTY master descriptor")
    }
}

impl Read for PollingPty {
    fn read(
        &mut self,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        match rustix::io::read(self, buffer) {
            // A Linux PTY returns EIO after its last slave closes.
            Err(Errno::IO) => Ok(0),
            result => result.map_err(Into::into),
        }
    }
}

impl Write for PollingPty {
    fn write(
        &mut self,
        buffer: &[u8],
    ) -> io::Result<usize> {
        rustix::io::write(self, buffer).map_err(Into::into)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PollingPty {
    fn drop(&mut self) {
        let _ = self.terminate_and_wait();
    }
}

fn master_fd(master: &dyn MasterPty) -> io::Result<BorrowedFd<'_>> {
    let raw = master
        .as_raw_fd()
        .ok_or_else(|| io::Error::other("PTY has no native master descriptor"))?;
    // The master owns this descriptor and keeps it open for this borrow.
    Ok(unsafe { BorrowedFd::borrow_raw(raw) })
}

fn open_child_fd(child: &dyn Child) -> io::Result<OwnedFd> {
    let pid = child
        .process_id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(process::Pid::from_raw)
        .ok_or_else(|| io::Error::other("PTY child has no process ID"))?;
    // The child has not been reaped, so its PID cannot have been reused.
    process::pidfd_open(pid, process::PidfdFlags::empty()).map_err(Into::into)
}

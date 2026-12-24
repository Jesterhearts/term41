use std::env;
use std::ffi::OsStr;
use std::io;
use std::io::Read;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use crate::MAX_HISTORY_BYTES;
use crate::ShellHistoryContext;
use crate::ShellHistoryError;

const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(10);
#[derive(Debug)]
pub(super) struct CommandOutput {
    pub(super) stdout: Vec<u8>,
}

pub(super) fn run_command<I, S>(
    context: ShellHistoryContext<'_>,
    command: impl AsRef<OsStr>,
    args: I,
    timeout: Duration,
) -> Result<CommandOutput, ShellHistoryError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let started = Instant::now();
    let program = Path::new(command.as_ref());
    let program = if program.is_absolute() {
        program.to_owned()
    } else if program
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        context
            .resolve(program)
            .ok_or_else(|| ShellHistoryError::Command(io::ErrorKind::NotFound.into()))?
    } else if context.environment.is_some() {
        context
            .find_on_path(program.as_os_str())
            .ok_or_else(|| ShellHistoryError::Command(io::ErrorKind::NotFound.into()))?
    } else {
        program.to_owned()
    };
    let mut command = Command::new(&program);
    if let Some(environment) = context.environment {
        command
            .env_clear()
            .envs(environment.iter().map(|(k, v)| (k, v)));
    }
    let cwd = context.working_directory();
    if let Some(cwd) = &cwd {
        command.current_dir(cwd);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Err(error)
            if program.is_absolute()
                && matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                )
                && cwd.is_some_and(|cwd| !cwd.is_dir()) =>
        {
            // A provider can still read its history after the saved cwd has
            // disappeared. Keep its executable and session environment.
            let fallback = context
                .home_directory()
                .filter(|home| home.is_dir())
                .or_else(|| env::current_dir().ok())
                .ok_or(ShellHistoryError::Command(error))?;
            command.current_dir(fallback).spawn()
        }
        result => result,
    }
    .map_err(ShellHistoryError::Command)?;

    let stdout = child.stdout.take().expect("child stdout is piped");
    let remaining = timeout.saturating_sub(started.elapsed());
    let result = wait_for_command(
        &mut child,
        program.as_os_str().to_owned(),
        remaining,
        stdout,
    );
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn wait_for_command(
    child: &mut Child,
    command_name: std::ffi::OsString,
    timeout: Duration,
    mut stdout: ChildStdout,
) -> Result<CommandOutput, ShellHistoryError> {
    let started = Instant::now();
    let timed_out = || ShellHistoryError::CommandTimedOut(command_name.clone());
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use rustix::fs::fcntl_getfl;
        use rustix::fs::fcntl_setfl;
        let flags =
            fcntl_getfl(&stdout).map_err(|error| ShellHistoryError::Command(error.into()))?;
        fcntl_setfl(&stdout, flags | OFlags::NONBLOCK)
            .map_err(|error| ShellHistoryError::Command(error.into()))?;
    }
    let mut bytes = Vec::new();
    let mut buf = [0; 16 * 1024];
    let mut eof = false;
    #[cfg(unix)]
    let exit_fd = provider_exit_fd(child);
    loop {
        let status = child.try_wait().map_err(ShellHistoryError::Command)?;
        if status.is_some_and(|status| !status.success()) {
            return Err(ShellHistoryError::CommandFailed(command_name));
        }
        if eof && status.is_some() {
            return Ok(CommandOutput { stdout: bytes });
        }
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(timed_out)?;
        if !eof {
            match read_provider_stdout(&mut stdout, &mut buf) {
                Ok(0) => {
                    eof = true;
                    continue;
                }
                Ok(n) if bytes.len() as u64 + n as u64 <= MAX_HISTORY_BYTES => {
                    bytes.extend_from_slice(&buf[..n]);
                    continue;
                }
                Ok(_) => {
                    return Err(ShellHistoryError::Command(io::Error::other(
                        "shell history output exceeds the size limit",
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(ShellHistoryError::Command(error)),
            }
        }
        // Reading a descendant's inherited pipe and waiting for the direct
        // child share a deadline. Stop polling either source once it finishes.
        #[cfg(unix)]
        let ready = wait_for_provider_activity(
            (!eof).then_some(&stdout),
            exit_fd.as_ref().filter(|_| status.is_none()),
            status.is_some(),
            remaining,
        );
        #[cfg(windows)]
        let ready = wait_for_provider_activity(child, eof, status.is_some(), remaining);
        match ready {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(ShellHistoryError::Command(error)),
        }
    }
}

#[cfg(target_os = "linux")]
fn provider_exit_fd(child: &Child) -> Option<std::os::fd::OwnedFd> {
    use rustix::process::Pid;
    use rustix::process::PidfdFlags;
    use rustix::process::pidfd_open;

    // The child has not been reaped, so its PID still identifies this process.
    let pid = Pid::from_child(child);
    pidfd_open(pid, PidfdFlags::empty()).ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn provider_exit_fd(_child: &Child) -> Option<std::os::fd::OwnedFd> {
    None
}

#[cfg(unix)]
fn wait_for_provider_activity(
    stdout: Option<&ChildStdout>,
    exit_fd: Option<&std::os::fd::OwnedFd>,
    exited: bool,
    remaining: Duration,
) -> io::Result<()> {
    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;
    use rustix::event::poll;

    // Older kernels and restricted environments may not provide a pidfd.
    let delay = if exited || exit_fd.is_some() {
        // Some Unix systems only accept signed millisecond poll timeouts.
        remaining.min(Duration::from_millis(i32::MAX as u64))
    } else {
        CHILD_POLL_INTERVAL.min(remaining)
    };
    let timeout = Timespec {
        tv_sec: delay.as_secs() as i64,
        tv_nsec: delay.subsec_nanos().into(),
    };
    let stdout = stdout.map(|pipe| PollFd::new(pipe, PollFlags::IN));
    let exit = exit_fd.map(|fd| PollFd::new(fd, PollFlags::IN));
    match (stdout, exit) {
        (Some(stdout), Some(exit)) => poll(&mut [stdout, exit], Some(&timeout)),
        (Some(fd), None) | (None, Some(fd)) => poll(&mut [fd], Some(&timeout)),
        (None, None) => {
            std::thread::sleep(delay);
            return Ok(());
        }
    }
    .map(|_| ())
    .map_err(io::Error::from)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn wait_for_provider_activity(
    child: &Child,
    eof: bool,
    exited: bool,
    remaining: Duration,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::WAIT_FAILED;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // The pipe has no readiness event for PeekNamedPipe. While it remains
    // open, periodically check it even if we are already waiting for exit.
    let delay = if eof {
        remaining
    } else {
        CHILD_POLL_INTERVAL.min(remaining)
    };
    if exited {
        std::thread::sleep(delay);
        return Ok(());
    }
    let millis = delay.as_nanos().div_ceil(1_000_000);
    let millis = millis.min((u32::MAX - 1) as u128) as u32;
    // SAFETY: Child owns the process handle throughout the finite wait.
    if unsafe { WaitForSingleObject(child.as_raw_handle(), millis) } == WAIT_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn read_provider_stdout(
    stdout: &mut ChildStdout,
    buf: &mut [u8],
) -> io::Result<usize> {
    stdout.read(buf)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read_provider_stdout(
    stdout: &mut ChildStdout,
    buf: &mut [u8],
) -> io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;

    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    // SAFETY: stdout owns the pipe handle and available is a valid output
    // pointer.
    let ok = unsafe {
        PeekNamedPipe(
            stdout.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::BrokenPipe {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    // This caller is the pipe's sole reader, so these bytes cannot be consumed
    // elsewhere.
    let len = buf.len().min(available as usize);
    stdout.read(&mut buf[..len])
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn command_stdout_can_exceed_pipe_capacity() {
        let output = run_command(
            ShellHistoryContext::default(),
            "head",
            ["-c", "1048576", "/dev/zero"],
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(output.stdout.len(), 1_048_576);
    }

    #[test]
    fn command_timeout_does_not_wait_for_stdout() {
        let error = run_command(
            ShellHistoryContext::default(),
            "sleep",
            ["5"],
            Duration::from_millis(30),
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }

    #[test]
    fn command_timeout_also_applies_to_stdout_after_child_exits() {
        let error = run_command(
            ShellHistoryContext::default(),
            "sh",
            ["-c", "sleep 2 & exit 0"],
            Duration::from_millis(450),
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }

    #[test]
    fn command_failure_is_reported_while_a_descendant_holds_stdout_open() {
        let error = run_command(
            ShellHistoryContext::default(),
            "sh",
            ["-c", "sleep 2 & exit 1"],
            Duration::from_millis(450),
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandFailed(_)));
    }

    #[test]
    fn command_timeout_also_applies_to_child_exit_after_stdout_closes() {
        let error = run_command(
            ShellHistoryContext::default(),
            "sh",
            ["-c", "exec >&-; exec sleep 5"],
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }
}

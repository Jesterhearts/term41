use std::env;
use std::ffi::OsStr;
use std::io;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::thread;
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
    let program = Path::new(command.as_ref());
    let command_name = program.to_string_lossy().into_owned();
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
            .find_on_path(&command_name)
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
    let result = wait_for_command(&mut child, command_name, timeout, stdout);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn wait_for_command(
    child: &mut std::process::Child,
    command_name: String,
    timeout: Duration,
    mut stdout: std::process::ChildStdout,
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
                Ok(0) => eof = true,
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
        thread::sleep(CHILD_POLL_INTERVAL.min(remaining));
    }
}

#[cfg(unix)]
fn read_provider_stdout(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
) -> io::Result<usize> {
    stdout.read(buf)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read_provider_stdout(
    stdout: &mut std::process::ChildStdout,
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
        let mut child = Command::new("sh")
            .args(["-c", "(sleep 1) & exit 0"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        assert!(child.wait().unwrap().success());
        let error = wait_for_command(
            &mut child,
            "sh".to_owned(),
            Duration::from_millis(50),
            stdout,
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }
}

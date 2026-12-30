//! OS-level subprocess lifecycle, framing, and watchdog helpers for internal
//! worker processes.

use std::io;
use std::io::Read;
use std::io::Write;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

#[cfg(windows)]
pub use windows::WindowsJobLimits;
#[cfg(windows)]
pub use windows::assign_child_to_job;
#[cfg(windows)]
pub use windows::assign_current_process_to_job;

/// Configure a worker [`Command`] with clean allocator settings, piped
/// stdin/stdout, silenced stderr, and platform process-isolation flags.
pub fn configure_command(
    command: &mut Command,
    own_process_group: bool,
) {
    crate::scrub_allocator_env(command);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    if own_process_group {
        use std::os::unix::process::CommandExt;

        command.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = own_process_group;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Forcefully terminate an unreaped worker child and, when configured with its
/// own Unix process group, any descendants still in that group.
pub fn kill_process_tree(
    child: &mut Child,
    own_process_group: bool,
) {
    #[cfg(unix)]
    if own_process_group {
        let group = rustix::process::Pid::from_child(child);
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    let _ = own_process_group;
    // Also signal the child directly in case it left its process group or
    // never entered one. Safe while `child` has not been reaped.
    let _ = child.kill();
}

/// Read a little-endian `u32` frame length and verify it does not exceed
/// `max_len`.
pub fn read_frame_len(
    reader: &mut impl Read,
    max_len: usize,
) -> io::Result<usize> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    let len = u32::from_le_bytes(bytes) as usize;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker frame exceeds maximum length",
        ));
    }
    Ok(len)
}

/// Read one `u32`-length-prefixed byte frame up to `max_len` bytes.
pub fn read_frame(
    reader: &mut impl Read,
    max_len: usize,
) -> io::Result<Vec<u8>> {
    let len = read_frame_len(reader, max_len)?;
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Write one `u32`-length-prefixed byte frame and flush the stream.
pub fn write_frame(
    writer: &mut impl Write,
    payload: &[u8],
) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "worker frame exceeds u32 length prefix",
        )
    })?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Wait for `children` to exit until `deadline`, then kill any remaining
/// children (and their Unix process groups when `own_process_group` is true)
/// and reap stragglers on a detached thread so shutdown stays bounded.
pub fn stop_children(
    mut children: Vec<Child>,
    own_process_group: bool,
    deadline: Instant,
    reaper_name: &'static str,
) {
    loop {
        children.retain_mut(child_still_running);
        if children.is_empty() {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5).min(remaining));
    }
    for child in &mut children {
        kill_process_tree(child, own_process_group);
    }
    reap_children_async(children, reaper_name);
}

/// Forcefully terminate `child` and reap it asynchronously if it does not exit
/// immediately.
pub fn kill_and_reap_async(
    mut child: Child,
    own_process_group: bool,
    reaper_name: &'static str,
) {
    kill_process_tree(&mut child, own_process_group);
    reap_children_async(vec![child], reaper_name);
}

fn reap_children_async(
    mut children: Vec<Child>,
    reaper_name: &'static str,
) {
    children.retain_mut(child_still_running);
    if !children.is_empty() {
        // A child can take longer to exit after a kill, for example if it is
        // waiting in the kernel. The application can exit while we reap it.
        let _ = std::thread::Builder::new()
            .name(reaper_name.into())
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

/// On Unix, spawn a watchdog thread that polls `stdin` for hangup/error and
/// kills this worker's process group when the parent disconnects.
///
/// The worker must already lead its own process group (`getpgrp() ==
/// getpid()`).
#[cfg(unix)]
pub fn watch_owner_pipe(thread_name: &str) -> io::Result<()> {
    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::process::Signal;
    use rustix::process::getpgrp;
    use rustix::process::getpid;
    use rustix::process::kill_process_group;

    let group = getpgrp();
    if group != getpid() {
        return Err(io::Error::other("worker must lead its process group"));
    }
    // Looking for HUP separately from the message reader works even when the
    // worker is blocked and its input channel is full.
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut fds = [PollFd::new(&stdin, PollFlags::empty())];
            loop {
                match rustix::event::poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Ok(_)
                        if !fds[0]
                            .revents()
                            .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) =>
                    {
                        continue;
                    }
                    _ => break,
                }
            }
            let _ = kill_process_group(group, Signal::KILL);
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_prefixed_frames_round_trip_and_enforce_limit() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"hello").unwrap();
        assert_eq!(wire, [5, 0, 0, 0, b'h', b'e', b'l', b'l', b'o']);
        assert_eq!(read_frame(&mut wire.as_slice(), 5).unwrap(), b"hello");

        let err = read_frame(&mut wire.as_slice(), 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::OwnedHandle;
    use std::os::windows::io::RawHandle;
    use std::process::Child;
    use std::ptr;

    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
    use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    use windows_sys::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION;
    use windows_sys::Win32::System::JobObjects::JobObjectExtendedLimitInformation;
    use windows_sys::Win32::System::JobObjects::SetInformationJobObject;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// Limits applied to a private Windows Job Object.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct WindowsJobLimits {
        pub kill_on_close: bool,
        pub process_memory_limit: Option<usize>,
    }

    /// Create a private Job Object with `limits` and assign the current
    /// process to it.
    pub fn assign_current_process_to_job(limits: WindowsJobLimits) -> io::Result<OwnedHandle> {
        // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle for the
        // current process.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `process` is a valid process handle for the duration of the
        // call.
        unsafe { assign_process_to_job(process, limits) }
    }

    /// Create a private Job Object with `limits` and assign `child` to it.
    pub fn assign_child_to_job(
        child: &Child,
        limits: WindowsJobLimits,
    ) -> io::Result<OwnedHandle> {
        // SAFETY: `child` keeps its Windows process handle open while borrowed.
        unsafe { assign_process_to_job(child.as_raw_handle(), limits) }
    }

    unsafe fn assign_process_to_job(
        process: RawHandle,
        limits: WindowsJobLimits,
    ) -> io::Result<OwnedHandle> {
        // SAFETY: Null attributes and name create a private, non-inheritable
        // job.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `CreateJobObjectW` returned a new, owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if limits.kill_on_close {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        if let Some(bytes) = limits.process_memory_limit {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            info.ProcessMemoryLimit = bytes;
        }
        // SAFETY: Both handles are live for the duration of these calls, and
        // `info` matches `JobObjectExtendedLimitInformation`.
        unsafe {
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&info).cast(),
                std::mem::size_of_val(&info) as u32,
            ) == 0
                || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(job)
    }
}

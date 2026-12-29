//! OS-level subprocess lifecycle helpers for internal worker processes.

use std::process::Child;
use std::process::Command;
use std::process::Stdio;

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

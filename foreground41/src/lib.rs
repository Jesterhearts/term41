//! Best-effort directory lookup for a terminal's foreground group leader.

use std::io;
use std::path::PathBuf;

#[cfg(any(windows, test))]
mod children;

/// Advisory job observations for one window. These samples cannot identify
/// the reader of terminal input and must never authorize a terminal reply.
#[derive(Default)]
pub struct JobMonitor {
    #[cfg(windows)]
    children: children::Samples,
}

impl JobMonitor {
    /// On Unix a separate foreground group indicates a job. ConPTY exposes
    /// no such group, so Windows reports only direct child activity.
    pub fn active(
        &mut self,
        shell: u32,
        group: Option<u32>,
        now: std::time::Instant,
    ) -> Option<bool> {
        #[cfg(windows)]
        {
            let _ = group;
            self.children.active(shell, now)
        }
        #[cfg(not(windows))]
        {
            let _ = now;
            foreground_job_active(shell, group)
        }
    }
}

/// Whether a group observation indicates a job other than the shell.
#[cfg(not(windows))]
pub fn foreground_job_active(
    shell: u32,
    group: Option<u32>,
) -> Option<bool> {
    group.map(|pid| pid != shell)
}

#[cfg(windows)]
pub const JOB_ENDED: &str = "Shell child processes finished";
#[cfg(not(windows))]
pub const JOB_ENDED: &str = "Shell regained the foreground";

/// Return the process directory at the time of lookup. The process can
/// exit or change directories at any time. Never use this for authorization.
pub fn working_directory(pid: u32) -> io::Result<PathBuf> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = lookup(pid)?;
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
fn lookup(pid: u32) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
}

#[cfg(target_os = "macos")]
fn lookup(pid: u32) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    // SAFETY: proc_vnodepathinfo contains integer fields and arrays of
    // integers. Zeroing also initializes unused bytes in the path buffer.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&info) as libc::c_int;
    // SAFETY: The flavor, output type and byte count match. The call is
    // synchronous and has exclusive access to info for its duration.
    let count = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    if count != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let path = info.pvi_cdir.vip_path.as_flattened();
    let end = path
        .iter()
        .position(|&b| b == 0)
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(OsString::from_vec(path[..end].iter().map(|&b| b as u8).collect()).into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn lookup(_: u32) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

#[test]
fn rejects_invalid_process_ids() {
    for pid in [0, u32::MAX] {
        assert_eq!(
            working_directory(pid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn finds_the_current_directory() {
    let actual = working_directory(std::process::id()).unwrap();
    assert_eq!(
        actual.canonicalize().unwrap(),
        std::env::current_dir().unwrap().canonicalize().unwrap()
    );
}

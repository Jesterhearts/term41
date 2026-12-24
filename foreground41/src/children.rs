//! Windows has no terminal foreground group. Observe only the transition
//! from one or more direct shell children to none, for notifications.

use std::collections::HashSet;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::sync::mpsc::{
    self,
};
use std::time::Duration;
use std::time::Instant;

use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
use windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W;
use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32FirstW;
use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32NextW;
use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPPROCESS;

#[derive(Default)]
pub(super) struct Samples {
    pending: Option<Receiver<io::Result<HashSet<u32>>>>,
    started: Option<Instant>,
    latest: Option<(Instant, HashSet<u32>)>,
}

impl Samples {
    pub(super) fn active(
        &mut self,
        shell: u32,
        now: Instant,
    ) -> Option<bool> {
        // Share a single background query across all tabs due this tick.
        // Never treat a failed or stale sample as a shell becoming idle.
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.latest = self.started.zip(result.ok());
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => self.pending = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.pending.is_none()
            && self
                .started
                .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(500))
        {
            let (tx, rx) = mpsc::channel();
            self.started = Some(now);
            runtime41::spawn_blocking(move || {
                let _ = tx.send(parent_ids());
            })
            .ok()?;
            self.pending = Some(rx);
        }
        let (at, parents) = self.latest.as_ref()?;
        (now.duration_since(*at) <= Duration::from_secs(1)).then(|| parents.contains(&shell))
    }
}

fn parent_ids() -> io::Result<HashSet<u32>> {
    // SAFETY: A successful snapshot transfers one handle to the caller.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: This is the sole owner of the valid snapshot handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut parents = HashSet::new();
    // SAFETY: The snapshot stays open and the initialized entry has the
    // required size for both calls. No references to the entry escape.
    unsafe {
        if Process32FirstW(snapshot.as_raw_handle(), &mut entry) == 0 {
            return Err(io::Error::last_os_error());
        }
        loop {
            parents.insert(entry.th32ParentProcessID);
            if Process32NextW(snapshot.as_raw_handle(), &mut entry) == 0 {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    Ok(parents)
                } else {
                    Err(error)
                };
            }
        }
    }
}

#[test]
fn failed_queries_do_not_signal_completion() {
    let now = Instant::now();
    let (tx, rx) = mpsc::channel();
    tx.send(Err(io::ErrorKind::PermissionDenied.into()))
        .unwrap();
    let mut samples = Samples {
        started: Some(now),
        pending: Some(rx),
        latest: None,
    };
    assert_eq!(samples.active(1, now), None);
}

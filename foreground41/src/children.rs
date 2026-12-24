//! Windows has no terminal foreground group. Observe only the transition
//! from one or more direct shell children to none, for notifications.

use std::collections::HashSet;
use std::io;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::sync::mpsc::{
    self,
};
use std::time::Duration;
use std::time::Instant;

type Snapshot = io::Result<HashSet<u32>>;

#[derive(Default)]
pub(super) struct Samples {
    pending: Option<Receiver<Snapshot>>,
    started: Option<Instant>,
    latest: Option<(Instant, HashSet<u32>)>,
}

impl Samples {
    #[cfg(windows)]
    pub(super) fn active(
        &mut self,
        shell: u32,
        now: Instant,
    ) -> Option<bool> {
        self.poll(shell, now, |tx| {
            runtime41::spawn_blocking(move || {
                let _ = tx.send(parent_ids());
            })
        })
    }

    fn poll(
        &mut self,
        shell: u32,
        now: Instant,
        request: impl FnOnce(mpsc::Sender<Snapshot>) -> io::Result<()>,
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
            request(tx).ok()?;
            self.pending = Some(rx);
        }
        let (at, parents) = self.latest.as_ref()?;
        (now.duration_since(*at) <= Duration::from_secs(1)).then(|| parents.contains(&shell))
    }
}

#[cfg(windows)]
fn parent_ids() -> Snapshot {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::OwnedHandle;

    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32FirstW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32NextW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPPROCESS;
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
    assert_eq!(samples.poll(1, now, |_| unreachable!()), None);
}

#[test]
fn tabs_share_snapshots_and_stale_results_do_not_signal_completion() {
    let mut samples = Samples::default();
    let now = Instant::now();
    let mut requests = Vec::new();
    let mut poll = |pid, elapsed| {
        let active = samples.poll(pid, now + Duration::from_millis(elapsed), |tx| {
            requests.push(tx);
            Ok(())
        });
        (active, requests.len(), requests.last().unwrap().clone())
    };
    let (active, _, first) = poll(7, 0);
    assert_eq!(active, None);
    first.send(Ok(HashSet::from([7]))).unwrap();
    assert_eq!(poll(7, 100).0, Some(true));
    assert_eq!(poll(8, 100).0, Some(false));
    assert_eq!(poll(7, 499).1, 1);
    let (_, count, second) = poll(7, 500);
    assert_eq!(count, 2);
    assert_eq!(poll(7, 1000).0, Some(true));
    assert_eq!(poll(7, 1001).0, None);
    second.send(Ok(HashSet::new())).unwrap();
    assert_eq!(poll(7, 1002).0, Some(false));
}

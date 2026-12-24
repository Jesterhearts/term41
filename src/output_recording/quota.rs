use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;

use super::RecordingEnd;
use super::retention::Publication;
use super::retention::prune_recordings;
use super::retention::require_unused_recording_path;

const QUOTA_LOCK_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const PENDING_RECORDING_FILE: &str = ".preparing";

struct RecordingQuota {
    lock: File,
    directory: PathBuf,
}

impl Drop for RecordingQuota {
    fn drop(&mut self) {
        // A concurrent PTY spawn can briefly inherit the descriptor before
        // exec.
        let _ = self.lock.unlock();
    }
}

pub(super) struct RecordingReservation {
    // Remove an unused reservation before releasing the quota lock.
    pending: tempfile::TempPath,
    quota: RecordingQuota,
}

impl RecordingReservation {
    pub(super) fn publish(
        self,
        destination: &Path,
        end: &Mutex<RecordingEnd>,
    ) -> io::Result<Publication> {
        prune_recordings(&self.quota.directory, destination, self.pending, end)
    }
}

pub(super) fn reserve_recording(path: &Path) -> io::Result<(File, RecordingReservation)> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("recording path has no parent"))?;
    let mut directory = std::fs::DirBuilder::new();
    directory.recursive(true);
    let mut file = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        directory.mode(0o700);
        file.mode(0o600);
        directory.create(parent)?;
        let mode = parent.symlink_metadata()?.permissions().mode();
        if mode & 0o077 != 0 || !parent.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("recordings directory must be private"));
        }
    }
    #[cfg(not(unix))]
    directory.create(parent)?;
    let quota_lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join(".quota.lock"))?;
    lock_recording_quota(&quota_lock, QUOTA_LOCK_TIMEOUT)?;
    let quota = RecordingQuota {
        lock: quota_lock,
        directory: parent.to_owned(),
    };
    require_unused_recording_path(path)?;
    // Only admitted recordings have a .rec name. If this process died
    // during preparation, the next quota lock owner can reuse this slot.
    let pending = quota.directory.join(PENDING_RECORDING_FILE);
    match std::fs::remove_file(&pending) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let pending = tempfile::TempPath::try_from_path(pending)?;
    let file = file
        .create_new(true)
        .read(true)
        .write(true)
        .open(&pending)?;
    file.lock()?;
    let reservation = RecordingReservation { pending, quota };
    Ok((file, reservation))
}

fn lock_recording_quota(
    lock: &File,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "recording quota is busy; try again",
                    ));
                }
                thread::sleep(remaining.min(Duration::from_millis(20)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::RecorderControl;
    use super::*;

    #[test]
    fn preparing_a_recording_times_out_while_the_quota_has_another_owner() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let prepared = RecorderControl::prepare(directory.join("held.rec")).unwrap();
        let destination = directory.join("blocked.rec");
        let Err(error) = RecorderControl::prepare(destination.clone()) else {
            panic!("preparation acquired a held lock");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!destination.exists());
        prepared.cancel_and_wait();
    }
}

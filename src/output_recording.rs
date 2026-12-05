use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

static RECORDING_FILENAME_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]-[minute]-[second].[subsecond digits:3]");
const MAX_RECORDING_BYTES: usize = 128 * 1024 * 1024;
const MAX_RECORDINGS_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_RECORDINGS: usize = 64;
static NEXT_RECORDING: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct RecorderControl {
    state: Arc<Mutex<RecorderState>>,
}

struct RecorderState {
    active: Option<ActiveRecorder>,
}

struct ActiveRecorder {
    path: PathBuf,
    file: BufWriter<File>,
    remaining: usize,
}

pub(crate) struct PreparedRecording(Option<ActiveRecorder>);

impl Drop for PreparedRecording {
    fn drop(&mut self) {
        if let Some(recording) = self.0.take() {
            drop(recording.file);
            let _ = std::fs::remove_file(recording.path);
        }
    }
}

impl RecorderControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RecorderState { active: None })),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.state.lock().active.is_some()
    }

    pub(crate) fn prepare(path: PathBuf) -> io::Result<PreparedRecording> {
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
        quota_lock.lock()?;
        prune_recordings(parent)?;
        let file = file.create_new(true).read(true).write(true).open(&path)?;
        if let Err(error) = file.lock() {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        Ok(PreparedRecording(Some(ActiveRecorder {
            path,
            file: BufWriter::new(file),
            remaining: MAX_RECORDING_BYTES,
        })))
    }

    pub(crate) fn start(
        &self,
        mut prepared: PreparedRecording,
    ) -> io::Result<()> {
        let mut state = self.state.lock();
        if state.active.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "already recording",
            ));
        }
        state.active = prepared.0.take();
        Ok(())
    }

    pub(crate) fn stop(&self) -> Option<PathBuf> {
        let mut state = self.state.lock();
        let mut active = state.active.take()?;
        if let Err(e) = active.file.flush() {
            warn!("failed to flush recording {}: {e}", active.path.display());
        }
        Some(active.path)
    }

    pub(crate) fn write_chunk(
        &self,
        bytes: &[u8],
    ) {
        let mut state = self.state.lock();
        let Some(active) = state.active.as_mut() else {
            return;
        };
        let len = bytes.len().min(active.remaining);
        if let Err(e) = active.file.write_all(&bytes[..len]) {
            warn!("failed to write recording {}: {e}", active.path.display());
            state.active = None;
            return;
        }
        active.remaining -= len;
        if active.remaining == 0 {
            if let Err(error) = active.file.flush() {
                warn!(
                    "failed to flush recording {}: {error}",
                    active.path.display()
                );
            }
            warn!(
                "recording {} stopped at its size limit",
                active.path.display()
            );
            state.active = None;
        }
    }
}

fn prune_recordings(directory: &Path) -> io::Result<()> {
    let mut total = MAX_RECORDING_BYTES as u64;
    let mut count = 1;
    let mut reserved = total;
    let mut completed = Vec::new();
    for entry in directory.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "rec") || !entry.file_type()?.is_file() {
            continue;
        }
        count += 1;
        match completed_recording(&path) {
            Ok(Some((modified, size))) => {
                total = total.saturating_add(size);
                completed.push((modified, path, size));
                continue;
            }
            Ok(None) => {}
            Err(error) => warn!("could not inspect recording {}: {error}", path.display()),
        }
        let bytes = entry
            .metadata()
            .map_or(0, |metadata| metadata.len())
            .max(MAX_RECORDING_BYTES as u64);
        total = total.saturating_add(bytes);
        reserved = reserved.saturating_add(bytes);
    }
    if reserved > MAX_RECORDINGS_BYTES || count - completed.len() > MAX_RECORDINGS {
        return Err(io::Error::other(
            "active recordings exhaust the recording quota",
        ));
    }
    completed.sort_unstable();
    for (_, path, size) in completed {
        if total <= MAX_RECORDINGS_BYTES && count <= MAX_RECORDINGS {
            break;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                total -= size;
                count -= 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                total -= size;
                count -= 1;
            }
            Err(error) => warn!("could not remove recording {}: {error}", path.display()),
        }
    }
    if total > MAX_RECORDINGS_BYTES || count > MAX_RECORDINGS {
        return Err(io::Error::other(
            "could not free enough space for a new recording",
        ));
    }
    Ok(())
}

fn completed_recording(path: &Path) -> io::Result<Option<(std::time::SystemTime, u64)>> {
    let file = File::open(path)?;
    // A shared lock also conflicts with the recorder's exclusive lock, and
    // works for completed recordings whose write permission has been removed.
    match file.try_lock_shared() {
        Ok(()) => {
            let metadata = file.metadata()?;
            Ok(Some((
                metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                metadata.len(),
            )))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub(crate) fn next_recording_path() -> Option<PathBuf> {
    let ts = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let stamp = ts
        .format(RECORDING_FILENAME_FORMAT)
        .expect("static recording timestamp format must be valid");
    let id = NEXT_RECORDING.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    Some(
        dirs::cache_dir()?
            .join("term41")
            .join("recordings")
            .join(format!("{stamp}-{pid}-{id}.rec")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_a_recording_prunes_completed_files_and_preserves_active_files() {
        let directory = std::env::temp_dir().join(format!(
            "term41-recording-quota-test-{}-{}",
            std::process::id(),
            NEXT_RECORDING.fetch_add(1, Ordering::Relaxed),
        ));
        let active = directory.join("active.rec");
        let recorder = RecorderControl::new();
        recorder
            .start(RecorderControl::prepare(active.clone()).unwrap())
            .unwrap();

        let old = directory.join("old.rec");
        let recent = directory.join("recent.rec");
        let file = File::create_new(&old).unwrap();
        file.set_len(MAX_RECORDINGS_BYTES - MAX_RECORDING_BYTES as u64 * 2)
            .unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
        drop(file);
        std::fs::write(&recent, b"keep").unwrap();

        let next = RecorderControl::new();
        next.start(RecorderControl::prepare(directory.join("next.rec")).unwrap())
            .unwrap();
        let remaining = (old.exists(), recent.exists(), active.exists());
        next.stop();
        recorder.stop();
        let canceled = directory.join("canceled.rec");
        let prepared = RecorderControl::prepare(canceled.clone()).unwrap();
        assert!(canceled.exists());
        drop(prepared);
        assert!(!canceled.exists());
        std::fs::remove_dir_all(directory).unwrap();
        assert_eq!(remaining, (false, true, true));
    }

    #[test]
    fn read_only_recordings_use_their_actual_size() {
        let directory = std::env::temp_dir().join(format!(
            "term41-recording-read-only-test-{}-{}",
            std::process::id(),
            NEXT_RECORDING.fetch_add(1, Ordering::Relaxed),
        ));
        let active = RecorderControl::prepare(directory.join("active.rec")).unwrap();
        let mut read_only = Vec::new();
        for index in 0..8 {
            let path = directory.join(format!("{index}.rec"));
            std::fs::write(&path, b"old").unwrap();
            let mut permissions = path.metadata().unwrap().permissions();
            read_only.push((path.clone(), permissions.clone()));
            permissions.set_readonly(true);
            std::fs::set_permissions(&path, permissions).unwrap();
            assert_eq!(completed_recording(&path).unwrap().unwrap().1, 3);
        }
        assert!(
            completed_recording(&directory.join("active.rec"))
                .unwrap()
                .is_none()
        );
        drop(RecorderControl::prepare(directory.join("next.rec")).unwrap());
        drop(active);
        for (path, permissions) in read_only {
            std::fs::set_permissions(path, permissions).unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}

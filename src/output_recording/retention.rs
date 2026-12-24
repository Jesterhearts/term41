use std::fs::DirEntry;
use std::fs::File;
use std::fs::ReadDir;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;

use super::MAX_RECORDING_BYTES;
use super::NEXT_RECORDING;
use super::RecordingEnd;

pub(super) const MAX_RECORDINGS_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const MAX_RECORDINGS: usize = 64;
pub(super) const STAGED_EVICTIONS: &str = ".evicting";
pub(super) const LEGACY_EVICTIONS: &str = ".evicted";
pub(super) const COMMITTED_EVICTIONS: &str = ".evicted-published";

pub(super) enum Publication {
    Published,
    Abandoned,
}

pub(super) fn require_unused_recording_path(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn prune_recordings(
    directory: &Path,
    destination: &Path,
    pending: tempfile::TempPath,
    end: &Mutex<RecordingEnd>,
) -> io::Result<Publication> {
    if matches!(*end.lock(), RecordingEnd::Abandoned) {
        return Ok(Publication::Abandoned);
    }
    let staging = directory.join(STAGED_EVICTIONS);
    let committed = directory.join(COMMITTED_EVICTIONS);
    restore_recordings(&staging, directory)?;
    // Older versions moved files here before publishing. There is no reliable
    // way to tell whether the replacement was published, so keep these files.
    restore_recordings(&directory.join(LEGACY_EVICTIONS), directory)?;
    require_unused_recording_path(destination)?;
    let cleanup = remove_evicted_recordings(&committed);
    let publish = || publish_pending_recording(destination, pending, end);

    let mut total = MAX_RECORDING_BYTES as u64;
    let mut count = 1;
    if let Err(error) = &cleanup {
        warn!(
            "could not clean up evicted recordings {}: {error}",
            committed.display()
        );
        if let Some(entries) = staging_entries(&committed)? {
            for entry in entries {
                let entry = entry?;
                if is_recording_entry(&entry)? {
                    total = total.saturating_add(entry.metadata()?.len());
                    count += 1;
                }
            }
        }
    }
    let mut reserved = total;
    let mut completed = Vec::new();
    for entry in directory.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        if path == destination {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        if !is_recording_entry(&entry)? {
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
    if total <= MAX_RECORDINGS_BYTES && count <= MAX_RECORDINGS {
        return publish();
    }
    if let Err(error) = cleanup {
        return Err(io::Error::other(format!(
            "could not clean up evicted recordings in {}: {error}",
            committed.display(),
        )));
    }
    if reserved > MAX_RECORDINGS_BYTES || count - completed.len() > MAX_RECORDINGS {
        return Err(io::Error::other(
            "active recordings exhaust the recording quota",
        ));
    }
    completed.sort_unstable();
    std::fs::create_dir(&staging)?;
    let reservation = stage_evictions(completed, total, count, &staging).and_then(|()| publish());
    settle_evictions(directory, &staging, &committed, reservation)
}

fn publish_pending_recording(
    destination: &Path,
    pending: tempfile::TempPath,
    end: &Mutex<RecordingEnd>,
) -> io::Result<Publication> {
    // Check after quota checks and staging. Do not hold the queue lock across
    // filesystem I/O: abandonment must stay responsive.
    if matches!(*end.lock(), RecordingEnd::Abandoned) {
        return Ok(Publication::Abandoned);
    }
    pending
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    // Persistence itself can stall. The quota lock still protects the new
    // destination and the staged files if abandonment raced with that call.
    if matches!(*end.lock(), RecordingEnd::Abandoned) {
        std::fs::remove_file(destination)?;
        return Ok(Publication::Abandoned);
    }
    Ok(Publication::Published)
}

fn settle_evictions(
    directory: &Path,
    staging: &Path,
    committed: &Path,
    reservation: io::Result<Publication>,
) -> io::Result<Publication> {
    if !matches!(reservation, Ok(Publication::Published)) {
        restore_recordings(staging, directory).map_err(|restore| {
            let reason = match &reservation {
                Ok(_) => "recording abandoned".to_owned(),
                Err(error) => error.to_string(),
            };
            io::Error::other(format!(
                "{reason}; restoring {}: {restore}",
                staging.display()
            ))
        })?;
        return reservation;
    }

    // Only mark the staged files safe to delete once the replacement exists.
    // If interrupted before the rename, the next start restores the old files
    // and counts both them and the published recording towards the quota.
    if let Err(error) =
        std::fs::rename(staging, committed).and_then(|()| remove_evicted_recordings(committed))
    {
        warn!(
            "could not commit or clean up evictions in {}: {error}",
            directory.display()
        );
    }
    Ok(Publication::Published)
}

fn stage_evictions(
    completed: Vec<(std::time::SystemTime, PathBuf, u64)>,
    mut total: u64,
    mut count: usize,
    staging: &Path,
) -> io::Result<()> {
    for (_, path, size) in completed {
        if total <= MAX_RECORDINGS_BYTES && count <= MAX_RECORDINGS {
            return Ok(());
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        // Windows can rename a read-only file but cannot remove it.
        if cfg!(windows)
            && path
                .metadata()
                .is_ok_and(|metadata| metadata.permissions().readonly())
        {
            continue;
        }
        match std::fs::rename(&path, staging.join(name)) {
            Ok(()) => {
                total -= size;
                count -= 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                total -= size;
                count -= 1;
            }
            Err(error) => warn!(
                "could not stage recording {} for removal: {error}",
                path.display()
            ),
        }
    }
    if total > MAX_RECORDINGS_BYTES || count > MAX_RECORDINGS {
        return Err(io::Error::other(
            "could not free enough space for a new recording",
        ));
    }
    Ok(())
}

fn remove_evicted_recordings(directory: &Path) -> io::Result<()> {
    let Some(entries) = staging_entries(directory)? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        if is_recording_entry(&entry)? {
            std::fs::remove_file(entry.path())?;
        }
    }
    std::fs::remove_dir(directory)
}

fn staging_entries(path: &Path) -> io::Result<Option<ReadDir>> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    #[cfg(windows)]
    let is_reparse_point = {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    };
    #[cfg(not(windows))]
    let is_reparse_point = false;
    if !metadata.is_dir() || is_reparse_point {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "recording staging path is not a directory: {}",
                path.display()
            ),
        ));
    }
    path.read_dir().map(Some)
}

fn is_recording_entry(entry: &DirEntry) -> io::Result<bool> {
    Ok(entry.path().extension().is_some_and(|ext| ext == "rec") && entry.file_type()?.is_file())
}

fn restore_recordings(
    staging: &Path,
    directory: &Path,
) -> io::Result<()> {
    let Some(entries) = staging_entries(staging)? else {
        return Ok(());
    };
    let mut has_unrelated_entries = false;
    for entry in entries {
        let entry = entry?;
        if !is_recording_entry(&entry)? {
            has_unrelated_entries = true;
            continue;
        }
        let original = directory.join(entry.file_name());
        let mut saved = tempfile::TempPath::try_from_path(entry.path())?;
        // If recovery fails, leave the original in staging for the next try.
        saved.disable_cleanup(true);
        let mut destination = original.clone();
        loop {
            match saved.persist_noclobber(&destination) {
                Ok(()) => break,
                Err(error)
                    if error.error.kind() == io::ErrorKind::AlreadyExists
                        || destination.symlink_metadata().is_ok() =>
                {
                    saved = error.path;
                    let id = NEXT_RECORDING.fetch_add(1, Ordering::Relaxed);
                    let pid = std::process::id();
                    destination = original.with_file_name(format!("recovered-{pid}-{id}.rec"));
                }
                Err(error) => return Err(error.error),
            }
        }
    }
    if !has_unrelated_entries {
        std::fs::remove_dir(staging)?;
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

#[cfg(test)]
mod tests {
    use super::super::RecorderControl;
    use super::super::quota::PENDING_RECORDING_FILE;
    use super::*;

    #[test]
    fn abandonment_before_publication_restores_staged_evictions() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let destination = directory.join("new.rec");
        let staging = directory.join(STAGED_EVICTIONS);
        let committed = directory.join(COMMITTED_EVICTIONS);
        let old = directory.join("old.rec");
        let pending = tempfile::NamedTempFile::new_in(directory)
            .unwrap()
            .into_temp_path();
        let pending_path = pending.to_path_buf();
        std::fs::write(&old, b"keep").unwrap();
        std::fs::create_dir(&staging).unwrap();
        stage_evictions(
            vec![(std::time::SystemTime::UNIX_EPOCH, old.clone(), 4)],
            4,
            MAX_RECORDINGS + 1,
            &staging,
        )
        .unwrap();
        assert!(!old.exists());

        let end = Mutex::new(RecordingEnd::Abandoned);
        let publication = publish_pending_recording(&destination, pending, &end);
        let publication = settle_evictions(directory, &staging, &committed, publication).unwrap();
        assert!(matches!(publication, Publication::Abandoned));
        assert_eq!(std::fs::read(old).unwrap(), b"keep");
        for path in [destination, pending_path, staging, committed] {
            assert!(!path.exists(), "{} still exists", path.display());
        }
    }

    #[test]
    fn recovery_moves_only_regular_recordings() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let staging = directory.join(STAGED_EVICTIONS);
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("saved.rec"), b"saved").unwrap();
        std::fs::write(staging.join("note.txt"), b"unrelated").unwrap();
        std::fs::create_dir(staging.join("nested.rec")).unwrap();
        std::fs::write(staging.join("nested.rec/file.rec"), b"nested").unwrap();
        #[cfg(unix)]
        {
            let target = directory.join("target");
            std::fs::write(&target, b"target").unwrap();
            std::os::unix::fs::symlink(&target, staging.join("link.rec")).unwrap();
        }

        restore_recordings(&staging, directory).unwrap();
        assert_eq!(
            std::fs::read(directory.join("saved.rec")).unwrap(),
            b"saved"
        );
        assert!(!staging.join("saved.rec").exists());
        assert!(!directory.join("note.txt").exists());
        assert!(!directory.join("nested.rec").exists());
        assert_eq!(
            std::fs::read(staging.join("note.txt")).unwrap(),
            b"unrelated"
        );
        assert_eq!(
            std::fs::read(staging.join("nested.rec/file.rec")).unwrap(),
            b"nested"
        );
        #[cfg(unix)]
        {
            assert!(!directory.join("link.rec").exists());
            assert!(
                staging
                    .join("link.rec")
                    .symlink_metadata()
                    .unwrap()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(directory.join("target")).unwrap(), b"target");
        }
    }

    #[test]
    fn read_only_recordings_use_their_actual_size() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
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
            completed_recording(&directory.join(PENDING_RECORDING_FILE))
                .unwrap()
                .is_none()
        );
        active.cancel_and_wait();
        for (path, permissions) in read_only {
            std::fs::set_permissions(path, permissions).unwrap();
        }
    }
}

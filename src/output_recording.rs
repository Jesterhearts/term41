use std::fs::File;
use std::io;
use std::io::BufWriter;
use std::io::Write;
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

impl RecorderControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RecorderState { active: None })),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.state.lock().active.is_some()
    }

    pub(crate) fn start(
        &self,
        path: PathBuf,
    ) -> io::Result<()> {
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
        let file = file.create_new(true).write(true).open(&path)?;
        self.state.lock().active = Some(ActiveRecorder {
            path,
            file: BufWriter::new(file),
            remaining: MAX_RECORDING_BYTES,
        });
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

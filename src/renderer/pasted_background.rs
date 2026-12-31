use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use config41::Config;
use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;
use image41::background::MAX_SOURCE_BYTES;

static NEXT_PASTE: AtomicU64 = AtomicU64::new(0);
static WALLPAPER_GENERATION: AtomicU64 = AtomicU64::new(0);
static WALLPAPER_REVISION: AtomicU64 = AtomicU64::new(0);
static PASTE_FILES: parking_lot::Mutex<PasteFiles> = parking_lot::Mutex::new(PasteFiles {
    saved_generation: None,
    cleared_generation: 0,
});
static CACHED_WALLPAPER: parking_lot::Mutex<Option<CachedWallpaper>> =
    parking_lot::Mutex::new(None);
static WALLPAPER_IO_SLOTS: runtime41::BoundedSlots = runtime41::BoundedSlots::new(4);
const SAVED_WALLPAPER: &str = "pasted_background.image";

struct PasteFiles {
    saved_generation: Option<u64>,
    cleared_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileIdentity {
    fn from_path(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self::from_metadata(&meta))
    }

    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

#[derive(Clone)]
struct CachedWallpaper {
    path: PathBuf,
    generation: Option<u64>,
    file_id: Option<FileIdentity>,
    revision: u64,
}

fn next_wallpaper_revision() -> u64 {
    WALLPAPER_REVISION.fetch_add(1, Ordering::AcqRel) + 1
}

fn begin_wallpaper_paste() -> u64 {
    WALLPAPER_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

pub(crate) fn begin_wallpaper_clear() -> u64 {
    WALLPAPER_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

/// Directory where `PasteAsBackground` persists images.
/// `~/.local/share/term41/` on Linux, `~/Library/Application Support/term41/`
/// on macOS, `%APPDATA%\term41\` on Windows. Returns `None` on platforms
/// where `dirs` can't resolve a data dir (rare - usually broken environment).
fn pasted_background_dir() -> Option<PathBuf> {
    config41::data_dir_path()
}

static WALLPAPER_DISCOVERY_SLOTS: runtime41::BoundedSlots = runtime41::BoundedSlots::new(1);

pub(crate) fn wallpaper_io_in_progress() -> bool {
    WALLPAPER_IO_SLOTS.has_active()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiscoveryOutcome {
    Unchanged,
    Found,
    Cleared(u64),
}

/// Refresh the in-memory wallpaper cache during off-thread window preparation
/// so `effective_background` stays in sync with persisted wallpapers (including
/// changes from another `term41` process) even when no startup preview runs.
fn discover_pasted_background() -> DiscoveryOutcome {
    discover_pasted_background_in(pasted_background_dir().as_deref())
}

/// Spawn non-blocking wallpaper discovery for a launching window so slow or
/// network-mounted data directories never delay window creation or first paint.
pub(crate) fn spawn_discover_pasted_background(events: crate::app_events::WindowEventSender) {
    let Some(slot) = WALLPAPER_DISCOVERY_SLOTS.try_acquire() else {
        return;
    };
    let _ = runtime41::spawn_blocking(move || {
        let _slot = slot;
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(discover_pasted_background))
                .unwrap_or(DiscoveryOutcome::Unchanged);
        match outcome {
            DiscoveryOutcome::Unchanged => {}
            DiscoveryOutcome::Found => {
                events.send(crate::app_events::AppEvent::PastedBackgroundDiscovered);
            }
            DiscoveryOutcome::Cleared(generation) => {
                events.send(crate::app_events::AppEvent::PastedBackgroundCleared(
                    generation,
                ));
            }
        }
    });
}

fn discover_pasted_background_in(dir: Option<&Path>) -> DiscoveryOutcome {
    let mut files = PASTE_FILES.lock();
    let found = match scan_pasted_background_in(dir) {
        Ok(found) => found,
        Err(_) => return DiscoveryOutcome::Unchanged,
    };
    if let Some((path, file_id)) = found {
        let mut cached = CACHED_WALLPAPER.lock();
        let unchanged = cached.as_ref().is_some_and(|entry| {
            entry.path == path
                && entry.generation == files.saved_generation
                && entry.file_id.as_ref() == Some(&file_id)
        });
        if unchanged {
            return DiscoveryOutcome::Unchanged;
        }
        *cached = Some(CachedWallpaper {
            path,
            generation: files.saved_generation,
            file_id: Some(file_id),
            revision: next_wallpaper_revision(),
        });
        DiscoveryOutcome::Found
    } else {
        let previous_saved = files.saved_generation.take();
        let mut cached = CACHED_WALLPAPER.lock();
        let had_cached = cached.take().is_some();
        if !had_cached && previous_saved.is_none() {
            return DiscoveryOutcome::Unchanged;
        }
        // Clear up through the removed paste's generation (or 0 for a startup
        // persisted file) so existing GPU windows revert to the configured
        // background without canceling or overwriting any newer in-flight
        // paste.
        let clear_generation = previous_saved.unwrap_or(0);
        files.cleared_generation = files.cleared_generation.max(clear_generation);
        DiscoveryOutcome::Cleared(clear_generation)
    }
}

/// Find an existing pasted-background file, regardless of extension, without
/// mutating `CACHED_WALLPAPER`. Keeping preview lookup read-only ensures the
/// dedicated discovery worker still observes the first cache population and
/// emits `AppEvent::PastedBackgroundDiscovered`.
pub(crate) fn find_pasted_background() -> Option<PathBuf> {
    find_pasted_background_file()
}

fn find_pasted_background_file() -> Option<PathBuf> {
    find_pasted_background_file_in(pasted_background_dir().as_deref())
}

fn find_pasted_background_file_in(dir: Option<&Path>) -> Option<PathBuf> {
    scan_pasted_background_in(dir)
        .ok()
        .flatten()
        .map(|(path, _)| path)
}

fn scan_pasted_background_in(
    dir: Option<&Path>
) -> std::io::Result<Option<(PathBuf, FileIdentity)>> {
    let Some(dir) = dir else {
        return Err(std::io::Error::other("no data directory is available"));
    };
    let saved = dir.join(SAVED_WALLPAPER);
    match std::fs::metadata(&saved) {
        Ok(meta) if meta.is_file() => return Ok(Some((saved, FileIdentity::from_metadata(&meta)))),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("pasted_background."))
        {
            let path = entry.path();
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    return Ok(Some((path, FileIdentity::from_metadata(&meta))));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(None)
}

/// Delete every `pasted_background.*` file in the data directory so a
/// fresh paste doesn't leave a stale file from a previous format.
/// Returns `Ok(Some(generation))` when this clear completed without being
/// superseded by a newer paste or clear request.
pub(crate) fn clear_pasted_backgrounds_for(generation: u64) -> std::io::Result<Option<u64>> {
    clear_pasted_backgrounds_in(generation, pasted_background_dir().as_deref())
}

fn clear_pasted_backgrounds_in(
    generation: u64,
    dir: Option<&Path>,
) -> std::io::Result<Option<u64>> {
    let mut files = PASTE_FILES.lock();
    if files.cleared_generation >= generation {
        return Ok(None);
    }
    if files
        .saved_generation
        .is_some_and(|saved| saved > generation)
    {
        files.cleared_generation = generation;
        // Preserve the newer saved file and cache entry, but still broadcast
        // the clear generation so other open windows showing an older
        // wallpaper revert while the window with the newer paste keeps it.
        return Ok(Some(generation));
    }
    remove_pasted_backgrounds_except_in(dir, None)?;
    files.cleared_generation = generation;
    files.saved_generation = None;
    *CACHED_WALLPAPER.lock() = None;
    Ok(Some(generation))
}

pub(crate) fn spawn_clear_pasted_backgrounds(
    proxy: crate::app_events::WindowProxy,
    generation: u64,
) -> std::io::Result<()> {
    spawn_clear_pasted_backgrounds_with(proxy, generation, clear_pasted_backgrounds_for)
}

pub(crate) fn spawn_clear_pasted_backgrounds_with(
    proxy: crate::app_events::WindowProxy,
    generation: u64,
    clear_files: impl FnOnce(u64) -> std::io::Result<Option<u64>> + Send + 'static,
) -> std::io::Result<()> {
    let slot = WALLPAPER_IO_SLOTS
        .try_acquire()
        .ok_or_else(|| std::io::Error::other("too many wallpaper operations are running"))?;
    runtime41::spawn_blocking(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            clear_files(generation)
        }))
        .unwrap_or_else(|_| Err(std::io::Error::other("wallpaper clear worker stopped")));
        // Release the slot before notifying the event loop so shutdown checks
        // see the finished work on the wakeup.
        drop(slot);
        match result {
            Ok(Some(generation)) => {
                // Broadcast at the app level so remaining windows still clear
                // even if the requesting window closed before cleanup finished.
                proxy.pasted_background_cleared(generation);
            }
            Ok(None) => {}
            Err(error) => {
                proxy.send_event(crate::window_host::WindowMessage::WallpaperClearFailed(
                    error.to_string(),
                ));
            }
        }
    })?;
    Ok(())
}

pub(crate) struct SavedWallpaperPaste {
    pub(crate) generation: u64,
    pub(crate) revision: u64,
    pub(crate) path: PathBuf,
    pub(crate) playback: BackgroundPlayback,
    pub(crate) first: std::sync::Arc<BackgroundFrame>,
}

/// Release staged wallpaper files off the UI thread so slow or unavailable
/// filesystems cannot block window close or GPU fallback.
pub(crate) fn discard_wallpaper_paste_off_ui_thread(paste: PreparedWallpaperPaste) {
    let _ = runtime41::spawn_blocking(move || drop(paste));
}

pub(crate) fn spawn_save_software_wallpaper(
    proxy: crate::app_events::WindowProxy,
    paste: PreparedWallpaperPaste,
) -> std::io::Result<()> {
    let Some(slot) = WALLPAPER_IO_SLOTS.try_acquire() else {
        discard_wallpaper_paste_off_ui_thread(paste);
        return Err(std::io::Error::other(
            "too many wallpaper operations are running",
        ));
    };
    runtime41::spawn_blocking(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let PreparedWallpaperPaste {
                file,
                playback,
                first,
            } = paste;
            let generation = file.generation();
            let saved = file.save(&playback)?;
            Ok(saved.map(|(path, revision)| {
                Box::new(SavedWallpaperPaste {
                    generation,
                    revision,
                    path,
                    playback,
                    first,
                })
            }))
        }))
        .unwrap_or_else(|_| Err(std::io::Error::other("wallpaper save worker stopped")))
        .map_err(|error: std::io::Error| error.to_string());
        drop(slot);
        proxy.send_event(crate::window_host::WindowMessage::SoftwareWallpaperSaved(
            result,
        ));
    })?;
    Ok(())
}

fn remove_pasted_backgrounds_except(keep: Option<&Path>) -> std::io::Result<()> {
    remove_pasted_backgrounds_except_in(pasted_background_dir().as_deref(), keep)
}

fn remove_pasted_backgrounds_except_in(
    dir: Option<&Path>,
    keep: Option<&Path>,
) -> std::io::Result<()> {
    let Some(dir) = dir else {
        return Ok(());
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if keep.is_none_or(|keep| keep != entry.path())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("pasted_background."))
        {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// Resolve the wallpaper and its generation without blocking on filesystem I/O.
///
/// Intentional policy: reads this process's in-memory cache maintained by
/// off-thread window preparation, paste saves, and clears so UI-thread callers
/// (including config reloads) never contend on `PASTE_FILES` or scan the data
/// directory. External changes from another `term41` process are picked up on
/// the next window preparation.
pub(crate) fn effective_background(config: &Config) -> ResolvedBackground {
    if let Some(saved) = CACHED_WALLPAPER.lock().clone() {
        ResolvedBackground::Pasted {
            path: saved.path,
            generation: saved.generation,
            revision: saved.revision,
        }
    } else {
        ResolvedBackground::Configured(config.background_image.clone())
    }
}

pub(crate) enum ResolvedBackground {
    Pasted {
        path: PathBuf,
        generation: Option<u64>,
        revision: u64,
    },
    Configured(Option<PathBuf>),
}

impl ResolvedBackground {
    pub(crate) fn into_parts(self) -> (Option<PathBuf>, Option<u64>, Option<u64>) {
        match self {
            Self::Pasted {
                path,
                generation,
                revision,
            } => (Some(path), generation, Some(revision)),
            Self::Configured(path) => (path, None, None),
        }
    }
}

pub(crate) struct WallpaperPaste {
    generation: u64,
    staging: Arc<StagedWallpaper>,
    destination: PathBuf,
}

pub(crate) struct StagedWallpaper(PathBuf);

impl Drop for StagedWallpaper {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) struct PreparedWallpaperPaste {
    pub(crate) file: WallpaperPaste,
    pub(crate) playback: BackgroundPlayback,
    pub(crate) first: std::sync::Arc<BackgroundFrame>,
}

static WALLPAPER_PASTE_SLOTS: runtime41::BoundedSlots = runtime41::BoundedSlots::new(4);

pub(crate) struct WallpaperPasteWorker {
    result: Option<mpsc::Receiver<std::io::Result<PreparedWallpaperPaste>>>,
    canceled: Arc<AtomicBool>,
    _release_staging: mpsc::Sender<()>,
}

impl WallpaperPasteWorker {
    pub(crate) fn start(render_thread: Arc<term41::RenderWake>) -> std::io::Result<Self> {
        let slot = WALLPAPER_PASTE_SLOTS
            .try_acquire()
            .ok_or_else(|| std::io::Error::other("too many wallpaper pastes are running"))?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let (release_staging, staging_released) = mpsc::channel();
        let generation = begin_wallpaper_paste();
        let canceled = Arc::new(AtomicBool::new(false));
        let worker_canceled = canceled.clone();
        runtime41::spawn_blocking(move || {
            let _slot = slot;
            let result =
                std::panic::catch_unwind(|| read_wallpaper_paste(generation, &worker_canceled))
                    .unwrap_or_else(|_| {
                        Err(std::io::Error::other("wallpaper paste worker stopped"))
                    });
            let staging = result
                .as_ref()
                .ok()
                .map(|paste| paste.file.retain_staging());
            let _ = sender.send(result);
            render_thread.notify();
            if let Some(staging) = staging {
                let _ = staging_released.recv();
                drop(staging);
            }
        })?;
        Ok(Self {
            result: Some(receiver),
            canceled,
            _release_staging: release_staging,
        })
    }

    pub(crate) fn try_finish(&mut self) -> Option<std::io::Result<PreparedWallpaperPaste>> {
        let result = match self.result.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(std::io::Error::other("wallpaper worker stopped"))
            }
        };
        self.result = None;
        Some(result)
    }
}

impl Drop for WallpaperPasteWorker {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
        // The worker holds the staging file until its release channel closes.
        // Drop the buffered result before that channel so cleanup stays there.
        self.result.take();
    }
}

impl WallpaperPaste {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    fn retain_staging(&self) -> Arc<StagedWallpaper> {
        self.staging.clone()
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn destination(&self) -> &Path {
        &self.destination
    }

    pub(crate) fn save(
        self,
        playback: &BackgroundPlayback,
    ) -> std::io::Result<Option<(PathBuf, u64)>> {
        let mut files = PASTE_FILES.lock();
        if files.cleared_generation >= self.generation
            || files
                .saved_generation
                .is_some_and(|saved| saved > self.generation)
        {
            return Ok(None);
        }
        playback.rename_source(&self.staging.0, &self.destination)?;
        let file_id = FileIdentity::from_path(&self.destination);
        let revision = next_wallpaper_revision();
        files.saved_generation = Some(self.generation);
        *CACHED_WALLPAPER.lock() = Some(CachedWallpaper {
            path: self.destination.clone(),
            generation: Some(self.generation),
            file_id,
            revision,
        });
        if let Err(error) = remove_pasted_backgrounds_except(Some(&self.destination)) {
            tracing::warn!("could not remove an older pasted wallpaper: {error}");
        }
        Ok(Some((self.destination.clone(), revision)))
    }
}

fn read_wallpaper_paste(
    generation: u64,
    canceled: &AtomicBool,
) -> std::io::Result<PreparedWallpaperPaste> {
    check_paste_canceled(canceled)?;
    let destination = pasted_background_dir()
        .map(|dir| dir.join(SAVED_WALLPAPER))
        .ok_or_else(|| std::io::Error::other("no data directory is available"))?;
    let clipboard = clip41::Clipboard::new();
    if let Some(bytes) = clipboard.get_raw_image_bytes()
        && infer::get(&bytes).is_some()
        && let Some(prepared) = prepare_wallpaper_bytes(generation, &destination, bytes, canceled)?
    {
        return Ok(prepared);
    }

    check_paste_canceled(canceled)?;
    let image = clipboard.read_image().map_err(std::io::Error::other)?;
    let mut bytes = Vec::new();
    utils41::encode_png_rgba(
        &mut bytes,
        image.width,
        image.height,
        &image.rgba,
        png::Compression::default(),
    )?;
    drop(image);
    prepare_wallpaper_bytes(generation, &destination, bytes, canceled)?
        .ok_or_else(|| std::io::Error::other("could not decode the pasted wallpaper"))
}

fn check_paste_canceled(canceled: &AtomicBool) -> std::io::Result<()> {
    if canceled.load(Ordering::Acquire) {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

/// A decoder rejection lets the caller try clipboard pixels instead.
fn prepare_wallpaper_bytes(
    generation: u64,
    destination: &Path,
    bytes: Vec<u8>,
    canceled: &AtomicBool,
) -> std::io::Result<Option<PreparedWallpaperPaste>> {
    check_paste_canceled(canceled)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    let dir = destination
        .parent()
        .expect("pasted background is inside the data directory");
    std::fs::create_dir_all(dir)?;
    let staging = dir.join(format!(
        ".wallpaper-paste-{}-{}",
        std::process::id(),
        NEXT_PASTE.fetch_add(1, Ordering::Relaxed),
    ));
    let mut file = std::fs::OpenOptions::new();
    file.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    let mut file = file.open(&staging)?;
    let paste = WallpaperPaste {
        generation,
        staging: Arc::new(StagedWallpaper(staging)),
        destination: destination.to_path_buf(),
    };
    let written = std::io::Write::write_all(&mut file, &bytes);
    drop(file);
    drop(bytes);
    written?;
    check_paste_canceled(canceled)?;
    let mut playback = BackgroundPlayback::open_with_activity(&paste.staging.0, false, false)?;
    let first = playback.first_frame_until_canceled(canceled);
    check_paste_canceled(canceled)?;
    Ok(first.map(|first| PreparedWallpaperPaste {
        file: paste,
        playback,
        first,
    }))
}

#[cfg(test)]
pub(crate) fn test_prepared_wallpaper_paste(
    generation: u64,
    destination: &Path,
) -> PreparedWallpaperPaste {
    let canceled = AtomicBool::new(false);
    let mut bytes = Vec::new();
    let rgba = [1, 2, 3, 255];
    utils41::encode_png_rgba(&mut bytes, 1, 1, &rgba, png::Compression::default()).unwrap();
    prepare_wallpaper_bytes(generation, destination, bytes, &canceled)
        .unwrap()
        .unwrap()
}

#[cfg(test)]
#[test]
fn rejected_wallpaper_can_fall_back_and_reuse_the_prepared_decoder() {
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join(SAVED_WALLPAPER);
    let canceled = AtomicBool::new(false);
    let mut bytes = Vec::new();
    let rgba = [1, 2, 3, 255];
    utils41::encode_png_rgba(&mut bytes, 1, 1, &rgba, png::Compression::default()).unwrap();
    let truncated = bytes[..8].to_vec();
    assert!(infer::get(&truncated).is_some());
    assert!(
        prepare_wallpaper_bytes(1, &destination, truncated, &canceled)
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    let prepared = prepare_wallpaper_bytes(1, &destination, bytes.clone(), &canceled)
        .unwrap()
        .unwrap();
    assert_eq!(prepared.first.pixels, rgba);
    assert_eq!(prepared.playback.last_sequence(), 1);
    prepared
        .playback
        .rename_source(&prepared.file.staging.0, &destination)
        .unwrap();
    let mut reopened = BackgroundPlayback::open(&destination).unwrap();
    assert!(reopened.shares_source(&prepared.playback.source()));
    assert!(Arc::ptr_eq(
        &reopened.first_frame().unwrap(),
        &prepared.first
    ));
    assert_eq!(std::fs::read(&destination).unwrap(), bytes);
    canceled.store(true, Ordering::Release);
    assert!(matches!(
        prepare_wallpaper_bytes(1, &destination, bytes, &canceled),
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted
    ));
}

#[cfg(test)]
#[test]
fn dropping_a_pending_paste_does_not_wait_for_a_blocked_worker() {
    use std::sync::mpsc;
    use std::time::Duration;

    let (result, receiver) = mpsc::sync_channel(1);
    let (release, _staging) = mpsc::channel();
    let canceled = Arc::new(AtomicBool::new(false));
    let worker = WallpaperPasteWorker {
        result: Some(receiver),
        canceled: canceled.clone(),
        _release_staging: release,
    };
    let (resume, blocked) = mpsc::channel();
    let read = std::thread::spawn(move || {
        blocked.recv().unwrap();
        drop(result);
    });
    let (done, returned) = mpsc::channel();
    let render = std::thread::spawn(move || {
        drop(worker);
        let _ = done.send(());
    });
    let promptly = returned.recv_timeout(Duration::from_secs(2)).is_ok();
    resume.send(()).unwrap();
    read.join().unwrap();
    render.join().unwrap();
    assert!(promptly);
    assert!(canceled.load(Ordering::Acquire));
}

#[cfg(test)]
static TEST_WALLPAPER_STATE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
#[test]
fn clearing_pasted_background_releases_the_pending_worker() {
    use std::time::Duration;

    let _serial = TEST_WALLPAPER_STATE.lock();
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join(SAVED_WALLPAPER);
    std::fs::write(&saved, b"wallpaper").unwrap();

    let (mut window, messages) = crate::window_host::headless_host();
    let (result, receiver) = mpsc::sync_channel(1);
    let (release_staging, staging_released) = mpsc::channel();
    let canceled = Arc::new(AtomicBool::new(false));
    window.session.wallpaper_paste = Some(WallpaperPasteWorker {
        result: Some(receiver),
        canceled: canceled.clone(),
        _release_staging: release_staging,
    });

    let dir_path = dir.path().to_path_buf();
    window.clear_pasted_background_with(move |generation| {
        clear_pasted_backgrounds_in(generation, Some(&dir_path))
    });

    // Pending paste worker is canceled immediately on the UI thread without
    // waiting for filesystem cleanup.
    assert!(window.session.wallpaper_paste.is_none());
    assert!(canceled.load(Ordering::Acquire));
    assert!(matches!(
        staging_released.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    assert!(
        result
            .send(Err(std::io::ErrorKind::Interrupted.into()))
            .is_err()
    );

    // Wait for the background clear worker to delete the file and broadcast
    // PastedBackgroundCleared at the app level (independent of the requesting
    // window staying open).
    let event = messages.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        event,
        crate::app_events::AppEvent::PastedBackgroundCleared(g) if g > 0
    ));
    assert!(!saved.exists());
}

#[cfg(test)]
#[test]
fn pending_wallpaper_clear_still_deletes_when_a_newer_paste_fails() {
    let _serial = TEST_WALLPAPER_STATE.lock();
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join(SAVED_WALLPAPER);
    std::fs::write(&saved, b"old-wallpaper").unwrap();

    let clear_gen = begin_wallpaper_clear();
    // A newer paste reserves a higher generation, then fails before saving.
    let failed_paste_gen = begin_wallpaper_paste();
    assert!(failed_paste_gen > clear_gen);

    let cleared = clear_pasted_backgrounds_in(clear_gen, Some(dir.path())).unwrap();
    assert_eq!(cleared, Some(clear_gen));
    assert!(!saved.exists());
}

#[cfg(test)]
#[test]
fn clear_broadcasts_generation_without_deleting_a_newer_saved_paste() {
    let _serial = TEST_WALLPAPER_STATE.lock();
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join(SAVED_WALLPAPER);
    std::fs::write(&saved, b"newer-wallpaper").unwrap();

    let clear_gen = begin_wallpaper_clear();
    let newer_gen = begin_wallpaper_paste();
    {
        let mut files = PASTE_FILES.lock();
        files.saved_generation = Some(newer_gen);
        *CACHED_WALLPAPER.lock() = Some(CachedWallpaper {
            path: saved.clone(),
            generation: Some(newer_gen),
            file_id: FileIdentity::from_path(&saved),
            revision: next_wallpaper_revision(),
        });
    }

    let cleared = clear_pasted_backgrounds_in(clear_gen, Some(dir.path())).unwrap();
    assert_eq!(cleared, Some(clear_gen));
    assert!(saved.exists());
    assert_eq!(PASTE_FILES.lock().saved_generation, Some(newer_gen));

    // A failed deletion must not advance cleared_generation, so earlier
    // in-flight pastes are not rejected after a failed clear.
    let before_cleared = PASTE_FILES.lock().cleared_generation;
    let failing_gen = begin_wallpaper_clear();
    let not_a_dir = dir.path().join("not-a-directory");
    std::fs::write(&not_a_dir, b"file").unwrap();
    {
        PASTE_FILES.lock().saved_generation = None;
    }
    assert!(clear_pasted_backgrounds_in(failing_gen, Some(&not_a_dir)).is_err());
    assert_eq!(PASTE_FILES.lock().cleared_generation, before_cleared);
}

#[cfg(test)]
#[test]
fn persisted_wallpaper_is_discovered_without_a_configured_background() {
    let _serial = TEST_WALLPAPER_STATE.lock();
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join(SAVED_WALLPAPER);
    std::fs::write(&saved, b"persisted-wallpaper").unwrap();

    {
        let mut files = PASTE_FILES.lock();
        files.saved_generation = None;
        *CACHED_WALLPAPER.lock() = None;
    }
    // Read-only preview lookup must not populate CACHED_WALLPAPER, so the
    // discovery worker still reports a change and notifies open windows.
    assert_eq!(
        find_pasted_background_file_in(Some(dir.path())),
        Some(saved.clone())
    );
    assert_eq!(
        discover_pasted_background_in(Some(dir.path())),
        DiscoveryOutcome::Found
    );

    let config = Config {
        background_image: None,
        background_opacity: 0.0,
        ..Config::default()
    };
    let first_revision = match effective_background(&config) {
        ResolvedBackground::Pasted {
            path,
            generation: None,
            revision,
        } => {
            assert_eq!(path, saved);
            revision
        }
        _ => panic!("expected pasted background"),
    };
    assert_eq!(
        discover_pasted_background_in(Some(dir.path())),
        DiscoveryOutcome::Unchanged
    );

    // Replacing the persisted file at the exact same path (as another term41
    // process does on paste) must report Found with a fresh revision so open
    // windows reload the replacement image.
    let replacement = dir.path().join("replacement.tmp");
    std::fs::write(&replacement, b"replacement-wallpaper-contents").unwrap();
    std::fs::rename(&replacement, &saved).unwrap();
    assert_eq!(
        discover_pasted_background_in(Some(dir.path())),
        DiscoveryOutcome::Found
    );
    let second_revision = match effective_background(&config) {
        ResolvedBackground::Pasted {
            path,
            generation: None,
            revision,
        } => {
            assert_eq!(path, saved);
            revision
        }
        _ => panic!("expected replaced pasted background"),
    };
    assert_ne!(second_revision, first_revision);

    // An I/O error during discovery (for example, an inaccessible or
    // non-directory path) must preserve the cached wallpaper instead of
    // broadcasting a false clear.
    let not_a_dir = dir.path().join("not-a-directory");
    std::fs::write(&not_a_dir, b"file").unwrap();
    assert_eq!(
        discover_pasted_background_in(Some(&not_a_dir)),
        DiscoveryOutcome::Unchanged
    );
    assert!(matches!(
        effective_background(&config),
        ResolvedBackground::Pasted { path, .. } if path == saved
    ));

    // A subsequent discovery sees external deletion of the wallpaper file and
    // emits a clear token that supersedes the removed paste without canceling a
    // newer in-flight paste.
    let saved_gen = begin_wallpaper_paste();
    let inflight_gen = begin_wallpaper_paste();
    assert!(inflight_gen > saved_gen);
    {
        let mut files = PASTE_FILES.lock();
        files.saved_generation = Some(saved_gen);
        *CACHED_WALLPAPER.lock() = Some(CachedWallpaper {
            path: saved.clone(),
            generation: Some(saved_gen),
            file_id: FileIdentity::from_path(&saved),
            revision: next_wallpaper_revision(),
        });
    }
    std::fs::remove_file(&saved).unwrap();
    assert_eq!(
        discover_pasted_background_in(Some(dir.path())),
        DiscoveryOutcome::Cleared(saved_gen)
    );
    assert!(PASTE_FILES.lock().cleared_generation <= saved_gen);
    assert!(PASTE_FILES.lock().cleared_generation < inflight_gen);
    assert_eq!(
        discover_pasted_background_in(Some(dir.path())),
        DiscoveryOutcome::Unchanged
    );
    assert!(matches!(
        effective_background(&config),
        ResolvedBackground::Configured(None)
    ));
}

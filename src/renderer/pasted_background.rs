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
static PASTE_FILES: parking_lot::Mutex<PasteFiles> = parking_lot::Mutex::new(PasteFiles {
    generation: 0,
    saved_generation: None,
});
const SAVED_WALLPAPER: &str = "pasted_background.image";

struct PasteFiles {
    generation: u64,
    saved_generation: Option<u64>,
}

fn begin_wallpaper_paste() -> u64 {
    let mut files = PASTE_FILES.lock();
    files.generation = files.generation.wrapping_add(1);
    files.generation
}

/// Directory where `PasteAsBackground` persists images.
/// `~/.local/share/term41/` on Linux, `~/Library/Application Support/term41/`
/// on macOS, `%APPDATA%\term41\` on Windows. Returns `None` on platforms
/// where `dirs` can't resolve a data dir (rare - usually broken environment).
fn pasted_background_dir() -> Option<PathBuf> {
    config41::data_dir_path()
}

/// Find an existing pasted-background file, regardless of extension.
/// Returns the first match found; there should only ever be one because
/// saving a new file removes other variants.
pub(super) fn find_pasted_background() -> Option<PathBuf> {
    let _guard = PASTE_FILES.lock();
    find_pasted_background_file()
}

fn find_pasted_background_file() -> Option<PathBuf> {
    let dir = pasted_background_dir()?;
    let saved = dir.join(SAVED_WALLPAPER);
    if saved.is_file() {
        return Some(saved);
    }
    let entries = std::fs::read_dir(&dir).ok()?;
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("pasted_background."))
        {
            return Some(entry.path());
        }
    }
    None
}

/// Delete every `pasted_background.*` file in the data directory so a
/// fresh paste doesn't leave a stale file from a previous format.
/// Return the generation of this successful clear for the broadcast.
pub(super) fn clear_pasted_backgrounds() -> std::io::Result<u64> {
    let mut files = PASTE_FILES.lock();
    remove_pasted_backgrounds_except(None)?;
    files.generation = files.generation.wrapping_add(1);
    files.saved_generation = None;
    Ok(files.generation)
}

fn remove_pasted_backgrounds_except(keep: Option<&Path>) -> std::io::Result<()> {
    let Some(dir) = pasted_background_dir() else {
        return Ok(());
    };
    let entries = match std::fs::read_dir(&dir) {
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

/// Resolve the wallpaper and its generation from the same saved-file state.
/// A pasted file wins over the configured path, even if saved by an earlier
/// process and therefore has no generation in this process.
pub(super) fn effective_background(config: &Config) -> ResolvedBackground {
    let files = PASTE_FILES.lock();
    if let Some(path) = find_pasted_background_file() {
        ResolvedBackground::Pasted {
            path,
            generation: files.saved_generation,
        }
    } else {
        ResolvedBackground::Configured(config.background_image.clone())
    }
}

pub(super) enum ResolvedBackground {
    Pasted {
        path: PathBuf,
        generation: Option<u64>,
    },
    Configured(Option<PathBuf>),
}

impl ResolvedBackground {
    pub(super) fn into_path_and_generation(self) -> (Option<PathBuf>, Option<u64>) {
        match self {
            Self::Pasted { path, generation } => (Some(path), generation),
            Self::Configured(path) => (path, None),
        }
    }
}

/// Encode an RGBA byte buffer to PNG. Always RGBA8, since the
/// clipboard hands us pixels in that layout and the renderer reads them
/// back the same way, so there's no need for a more flexible encoder.
fn encode_png_rgba(
    output: impl std::io::Write,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> std::io::Result<()> {
    let mut encoder = png::Encoder::new(output, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
    writer
        .write_image_data(rgba)
        .map_err(std::io::Error::other)?;
    Ok(())
}

pub(super) struct WallpaperPaste {
    generation: u64,
    staging: Arc<StagedWallpaper>,
    destination: PathBuf,
}

pub(super) struct StagedWallpaper(PathBuf);

impl Drop for StagedWallpaper {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(super) struct PreparedWallpaperPaste {
    pub(super) file: WallpaperPaste,
    pub(super) playback: BackgroundPlayback,
    pub(super) first: std::sync::Arc<BackgroundFrame>,
}

pub(super) struct WallpaperPasteWorker {
    result: Option<mpsc::Receiver<std::io::Result<PreparedWallpaperPaste>>>,
    canceled: Arc<AtomicBool>,
    _release_staging: mpsc::Sender<()>,
}

impl WallpaperPasteWorker {
    pub(super) fn start(render_thread: Arc<term41::RenderWake>) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let (release_staging, staging_released) = mpsc::channel();
        let generation = begin_wallpaper_paste();
        let canceled = Arc::new(AtomicBool::new(false));
        let worker_canceled = canceled.clone();
        std::thread::Builder::new()
            .name("wallpaper-paste".into())
            .spawn(move || {
                let result = read_wallpaper_paste(generation, &worker_canceled);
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

    pub(super) fn try_finish(&mut self) -> Option<std::io::Result<PreparedWallpaperPaste>> {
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
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    fn retain_staging(&self) -> Arc<StagedWallpaper> {
        self.staging.clone()
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(super) fn destination(&self) -> &Path {
        &self.destination
    }

    pub(super) fn save(
        self,
        playback: &BackgroundPlayback,
    ) -> std::io::Result<Option<PathBuf>> {
        let mut files = PASTE_FILES.lock();
        if files.generation != self.generation {
            return Ok(None);
        }
        playback.rename_source(&self.staging.0, &self.destination)?;
        files.saved_generation = Some(self.generation);
        if let Err(error) = remove_pasted_backgrounds_except(Some(&self.destination)) {
            tracing::warn!("could not remove an older pasted wallpaper: {error}");
        }
        Ok(Some(self.destination.clone()))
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
    if let Some(bytes) = clip41::get_raw_image_bytes()
        && infer::get(&bytes).is_some()
        && let Some(prepared) = prepare_wallpaper_bytes(generation, &destination, bytes, canceled)?
    {
        return Ok(prepared);
    }

    check_paste_canceled(canceled)?;
    let image = clip41::Clipboard::new()
        .read_image()
        .map_err(std::io::Error::other)?;
    let mut bytes = Vec::new();
    encode_png_rgba(&mut bytes, image.width, image.height, &image.rgba)?;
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
#[test]
fn rejected_wallpaper_can_fall_back_and_reuse_the_prepared_decoder() {
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join(SAVED_WALLPAPER);
    let canceled = AtomicBool::new(false);
    let mut bytes = Vec::new();
    let rgba = [1, 2, 3, 255];
    encode_png_rgba(&mut bytes, 1, 1, &rgba).unwrap();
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

#[cfg(all(test, unix))]
#[test]
fn clearing_pasted_background_releases_the_pending_worker() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let mut renderer = super::test_support::connect_renderer(&mut window, renderer41::TabId(1));
    let (result, receiver) = mpsc::sync_channel(1);
    let (release_staging, staging_released) = mpsc::channel();
    let canceled = Arc::new(AtomicBool::new(false));
    renderer.wallpaper_paste = Some(WallpaperPasteWorker {
        result: Some(receiver),
        canceled: canceled.clone(),
        _release_staging: release_staging,
    });

    renderer.finish_clear_pasted_background(Ok(1));

    assert!(renderer.wallpaper_paste.is_none());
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
}

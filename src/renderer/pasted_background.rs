use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use config41::Config;
use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;

static NEXT_PASTE: AtomicU64 = AtomicU64::new(0);
static PASTE_FILES: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);
const SAVED_WALLPAPER: &str = "pasted_background.image";

pub(super) fn begin_wallpaper_paste() -> u64 {
    let mut generation = PASTE_FILES.lock();
    *generation = generation.wrapping_add(1);
    *generation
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
pub(super) fn clear_pasted_backgrounds() -> std::io::Result<()> {
    let mut generation = PASTE_FILES.lock();
    remove_pasted_backgrounds_except(None)?;
    *generation = generation.wrapping_add(1);
    Ok(())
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

/// Resolve which background image to actually load: pasted-image-on-disk
/// always wins over the config-supplied path. The "pasted always wins
/// until cleared" rule keeps the precedence one-line debuggable -
/// "does a pasted file exist?" is the whole question.
pub(crate) fn effective_bg_path(config: &Config) -> Option<PathBuf> {
    find_pasted_background().or_else(|| config.background_image.clone())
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
    staging: PathBuf,
    destination: PathBuf,
}

pub(super) struct PreparedWallpaperPaste {
    pub(super) file: WallpaperPaste,
    pub(super) playback: BackgroundPlayback,
    pub(super) first: std::sync::Arc<BackgroundFrame>,
}

pub(super) struct WallpaperPasteWorker {
    pub(super) result: std::sync::mpsc::Receiver<std::io::Result<PreparedWallpaperPaste>>,
    pub(super) thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WallpaperPasteWorker {
    fn drop(&mut self) {
        // Joining lets the worker reap its clipboard helper. The receiver
        // then drops any uncommitted result and removes its staging file.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl WallpaperPaste {
    #[cfg(feature = "hardware-accelerated")]
    pub(super) fn destination(&self) -> &Path {
        &self.destination
    }

    pub(super) fn save(
        self,
        playback: &BackgroundPlayback,
    ) -> std::io::Result<Option<PathBuf>> {
        let generation = PASTE_FILES.lock();
        if *generation != self.generation {
            return Ok(None);
        }
        playback.rename_source(&self.staging, &self.destination)?;
        if let Err(error) = remove_pasted_backgrounds_except(Some(&self.destination)) {
            tracing::warn!("could not remove an older pasted wallpaper: {error}");
        }
        Ok(Some(self.destination.clone()))
    }
}

impl Drop for WallpaperPaste {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.staging);
    }
}

pub(super) fn read_wallpaper_paste(generation: u64) -> std::io::Result<PreparedWallpaperPaste> {
    let bytes = clipboard_wallpaper()?;
    let destination = pasted_background_dir()
        .map(|dir| dir.join(SAVED_WALLPAPER))
        .ok_or_else(|| std::io::Error::other("no data directory is available"))?;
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
        staging,
        destination,
    };
    let written = std::io::Write::write_all(&mut file, &bytes);
    drop(file);
    written?;
    let mut playback = BackgroundPlayback::open(&paste.staging)?;
    let first = playback
        .first_frame()
        .ok_or_else(|| std::io::Error::other("could not decode the pasted wallpaper"))?;
    Ok(PreparedWallpaperPaste {
        file: paste,
        playback,
        first,
    })
}

fn clipboard_wallpaper() -> std::io::Result<std::sync::Arc<[u8]>> {
    if let Some(bytes) = clip41::get_raw_image_bytes()
        && infer::get(&bytes).is_some()
    {
        let bytes = std::sync::Arc::<[u8]>::from(bytes);
        if image41::background::supports_wallpaper(bytes.clone()) {
            return Ok(bytes);
        }
    }
    let image = clip41::Clipboard::new()
        .read_image()
        .map_err(std::io::Error::other)?;
    let mut data = Vec::new();
    encode_png_rgba(&mut data, image.width, image.height, &image.rgba)?;
    Ok(data.into())
}

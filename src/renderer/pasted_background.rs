use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use config41::Config;

static NEXT_PASTE: AtomicU64 = AtomicU64::new(0);
static PASTE_FILES: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);

pub(super) fn wallpaper_generation() -> u64 {
    *PASTE_FILES.lock()
}

/// Directory where `PasteAsBackground` persists images.
/// `~/.local/share/term41/` on Linux, `~/Library/Application Support/term41/`
/// on macOS, `%APPDATA%\term41\` on Windows. Returns `None` on platforms
/// where `dirs` can't resolve a data dir (rare - usually broken environment).
fn pasted_background_dir() -> Option<PathBuf> {
    config41::data_dir_path()
}

/// Build the full pasted-background path for a given file extension.
fn pasted_background_path(ext: &str) -> Option<PathBuf> {
    pasted_background_dir().map(|d| d.join(format!("pasted_background.{ext}")))
}

/// Find an existing pasted-background file, regardless of extension.
/// Returns the first match found; there should only ever be one because
/// saving a new file removes other variants.
pub(super) fn find_pasted_background() -> Option<PathBuf> {
    let _guard = PASTE_FILES.lock();
    let dir = pasted_background_dir()?;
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
pub(super) fn clear_pasted_backgrounds() {
    let mut generation = PASTE_FILES.lock();
    *generation = generation.wrapping_add(1);
    remove_pasted_backgrounds_except(None);
}

fn remove_pasted_backgrounds_except(keep: Option<&Path>) {
    let Some(dir) = pasted_background_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        if keep.is_none_or(|keep| keep != entry.path())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("pasted_background."))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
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

impl WallpaperPaste {
    pub(super) fn save(self) -> std::io::Result<Option<PathBuf>> {
        let generation = PASTE_FILES.lock();
        if *generation != self.generation {
            return Ok(None);
        }
        std::fs::rename(&self.staging, &self.destination)?;
        remove_pasted_backgrounds_except(Some(&self.destination));
        Ok(Some(self.destination.clone()))
    }
}

impl Drop for WallpaperPaste {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.staging);
    }
}

pub(super) fn read_wallpaper_paste(generation: u64) -> std::io::Result<WallpaperPaste> {
    let (extension, bytes) = clipboard_wallpaper()?;
    let destination = pasted_background_path(extension)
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
    Ok(paste)
}

fn clipboard_wallpaper() -> std::io::Result<(&'static str, std::sync::Arc<[u8]>)> {
    if let Some(bytes) = clip41::get_raw_image_bytes()
        && let Some(kind) = infer::get(&bytes)
    {
        let bytes = std::sync::Arc::<[u8]>::from(bytes);
        if image41::background::supports_wallpaper(bytes.clone()) {
            return Ok((kind.extension(), bytes));
        }
    }
    let image = clip41::Clipboard::new()
        .read_image()
        .map_err(std::io::Error::other)?;
    let mut data = Vec::new();
    encode_png_rgba(&mut data, image.width, image.height, &image.rgba)?;
    Ok(("png", data.into()))
}

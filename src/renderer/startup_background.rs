use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;

use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;
use renderer_sw41::StartupPresenter;

// One raw RGBA frame avoids image decompression on the window thread.
const MAX_SIDE: u32 = 1280;

pub(crate) struct StartupBackground {
    pub(super) path: PathBuf,
    pub(super) playback: BackgroundPlayback,
    pub(super) preview: Option<Arc<BackgroundFrame>>,
}

pub(crate) fn prepare(config: &config41::Config) -> mpsc::Receiver<StartupBackground> {
    let (sender, result) = mpsc::channel();
    if cfg!(feature = "oxideav")
        && let Some(path) = config.background_image.clone()
        && config.background_opacity != 0.0
        && let Err(error) = std::thread::Builder::new()
            .name("wallpaper-preview".into())
            .spawn(move || {
                // Do not persist clipboard contents or cover a pasted
                // wallpaper.
                if super::pasted_background::find_pasted_background().is_some() {
                    return;
                }
                let cache = dirs::cache_dir().map(|dir| dir.join("term41/startup-v1.rgba"));
                if let Err(error) = prepare_preview(path, cache.as_deref(), sender) {
                    tracing::debug!("Could not prepare startup wallpaper: {error}");
                }
            })
    {
        tracing::warn!("Could not start wallpaper preview worker: {error}");
    }
    result
}

impl StartupBackground {
    pub(crate) fn matches(
        &self,
        path: Option<&Path>,
    ) -> bool {
        path == Some(&self.path)
    }

    pub(crate) fn install(
        &self,
        presenter: &mut StartupPresenter,
        opacity: f32,
    ) {
        presenter.set_startup_background(
            self.path.clone(),
            opacity,
            self.playback.clone(),
            self.preview.clone(),
        );
    }
}

fn prepare_preview(
    path: PathBuf,
    cache: Option<&Path>,
    sender: mpsc::Sender<StartupBackground>,
) -> io::Result<()> {
    let (capture, first) = mpsc::channel();
    let (playback, key) = BackgroundPlayback::open_for_startup(&path, capture)?;
    let preview = cache.and_then(|file| read_preview(file, key)).map(Arc::new);
    let missing = preview.is_none();
    if sender
        .send(StartupBackground {
            path,
            playback,
            preview,
        })
        .is_err()
    {
        return Ok(());
    }
    if missing
        && let Some(cache) = cache
        && let Ok(frame) = first.recv()
        && let Some(preview) = frame.preview(MAX_SIDE)
    {
        save_preview(cache, key, &preview)?;
    }
    Ok(())
}

fn read_preview(
    path: &Path,
    key: u64,
) -> Option<BackgroundFrame> {
    let mut file = File::open(path).ok()?;
    let mut header = [0; 16];
    file.read_exact(&mut header).ok()?;
    if header[..8] != key.to_le_bytes() {
        return None;
    }
    let width = u32::from_le_bytes(header[8..12].try_into().ok()?);
    let height = u32::from_le_bytes(header[12..].try_into().ok()?);
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return None;
    }
    let len = (width * height * 4) as usize;
    if file.metadata().ok()?.len() != (header.len() + len) as u64 {
        return None;
    }
    let mut pixels = vec![0; len];
    file.read_exact(&mut pixels).ok()?;
    Some(BackgroundFrame {
        pixels,
        width,
        height,
        delay: None,
    })
}

fn save_preview(
    path: &Path,
    key: u64,
    frame: &BackgroundFrame,
) -> io::Result<()> {
    let dir = path.parent().expect("cache directory");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&key.to_le_bytes())?;
    file.write_all(&frame.width.to_le_bytes())?;
    file.write_all(&frame.height.to_le_bytes())?;
    file.write_all(&frame.pixels)?;
    file.persist(path)?;
    Ok(())
}

#[cfg(all(test, feature = "oxideav"))]
#[test]
fn preview_survives_restart_but_not_truncation_or_source_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("video.webm");
    let cache = dir.path().join("cache/preview");
    std::fs::write(
        &source,
        include_bytes!("../../image41/tests/fixtures/vp8-25fps.webm"),
    )
    .unwrap();
    let launch = || {
        let (sender, result) = mpsc::channel();
        prepare_preview(source.clone(), Some(&cache), sender).unwrap();
        result.recv().unwrap()
    };
    let mut cold = launch();
    assert!(cold.preview.is_none());
    let first = cold.playback.first_frame().unwrap();
    drop(cold);
    let warm = launch();
    let preview = warm.preview.unwrap();
    assert_eq!(preview.pixels, first.pixels);
    assert_eq!(warm.playback.last_sequence(), 0);
    drop(warm.playback);
    let bytes = std::fs::read(&cache).unwrap();
    File::options()
        .write(true)
        .open(&cache)
        .unwrap()
        .set_len(16)
        .unwrap();
    assert!(launch().preview.is_none());
    std::fs::write(&cache, bytes).unwrap();
    std::fs::write(&source, b"replacement").unwrap();
    assert!(launch().preview.is_none());
}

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

pub(crate) struct StartupWallpaper {
    path: Option<PathBuf>,
    opacity: f32,
    pending: mpsc::Receiver<StartupBackground>,
    background: Option<StartupBackground>,
}

impl StartupWallpaper {
    pub(crate) fn new(config: &config41::Config) -> Self {
        let path = enabled_path(config).map(Path::to_path_buf);
        Self {
            pending: prepare(path.as_deref(), || {}),
            path,
            opacity: config.background_opacity,
            background: None,
        }
    }

    pub(crate) fn reconcile(
        &mut self,
        config: &config41::Config,
        ready: impl FnOnce() + Send + 'static,
    ) -> bool {
        let path = enabled_path(config);
        let changed = if self.path.as_deref() != path {
            self.path = path.map(Path::to_path_buf);
            // A worker from an earlier configuration cannot publish to the new
            // receiver.
            self.pending = prepare(path, ready);
            self.background.take().is_some()
        } else {
            self.background.is_some() && self.opacity != config.background_opacity
        };
        self.opacity = config.background_opacity;
        changed
    }

    pub(crate) fn update(
        &mut self,
        presenter: Option<&mut StartupPresenter>,
        settings_changed: bool,
    ) -> bool {
        let prepared = self.pending.try_recv().ok();
        let changed = settings_changed || prepared.is_some();
        if let Some(prepared) = prepared {
            self.background = Some(prepared);
        }
        if let Some(presenter) = presenter.filter(|_| changed) {
            if let Some(background) = &self.background {
                background.install(presenter, self.opacity);
            } else {
                presenter.set_background(None, 0.0, false);
            }
            return true;
        }
        false
    }

    pub(crate) fn into_background(self) -> Option<StartupBackground> {
        self.background
    }
}

fn enabled_path(config: &config41::Config) -> Option<&Path> {
    config
        .background_image
        .as_deref()
        .filter(|_| config.background_opacity != 0.0)
}

fn prepare(
    path: Option<&Path>,
    ready: impl FnOnce() + Send + 'static,
) -> mpsc::Receiver<StartupBackground> {
    let (sender, result) = mpsc::channel();
    if cfg!(feature = "oxideav")
        && let Some(path) = path.map(Path::to_path_buf)
        && let Err(error) = std::thread::Builder::new()
            .name("wallpaper-preview".into())
            .spawn(move || {
                // Do not persist clipboard contents or cover a pasted
                // wallpaper.
                if super::pasted_background::find_pasted_background().is_some() {
                    return;
                }
                let cache = dirs::cache_dir().map(|dir| dir.join("term41/startup-v1.rgba"));
                if let Err(error) = prepare_preview(path, cache.as_deref(), move |preview| {
                    if sender.send(preview).is_err() {
                        return false;
                    }
                    ready();
                    true
                }) {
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
    publish: impl FnOnce(StartupBackground) -> bool,
) -> io::Result<()> {
    let (capture, first) = mpsc::channel();
    let (playback, key) = BackgroundPlayback::open_for_startup(&path, capture)?;
    let preview = cache.and_then(|file| read_preview(file, key)).map(Arc::new);
    let missing = preview.is_none();
    if !publish(StartupBackground {
        path,
        playback,
        preview,
    }) {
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
fn pending_window_updates_opacity_and_discards_stale_wallpaper() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.webm");
    std::fs::write(
        &path,
        include_bytes!("../../image41/tests/fixtures/vp8-25fps.webm"),
    )
    .unwrap();
    let (sender, pending) = mpsc::channel();
    let mut config = config41::Config {
        background_image: Some(path.clone()),
        background_opacity: 0.6,
        ..Default::default()
    };
    let mut wallpaper = StartupWallpaper {
        path: Some(path.clone()),
        opacity: config.background_opacity,
        pending,
        background: None,
    };
    let load = || {
        let (sender, receiver) = mpsc::channel();
        prepare_preview(path.clone(), None, |preview| sender.send(preview).is_ok()).unwrap();
        receiver.recv().unwrap()
    };
    assert!(sender.send(load()).is_ok());
    wallpaper.update(None, false);

    config.background_opacity = 0.3;
    assert!(wallpaper.reconcile(&config, || panic!("opacity must reuse the preview")));
    assert_eq!(wallpaper.opacity, 0.3);
    assert!(wallpaper.background.as_ref().unwrap().matches(Some(&path)));

    let stale = load();
    config.background_image = Some(dir.path().join("new.webp"));
    assert!(wallpaper.reconcile(&config, || {}));
    assert!(sender.send(stale).is_err());
    wallpaper.update(None, true);
    assert!(wallpaper.background.is_none());

    wallpaper.background = Some(load());
    config.background_opacity = 0.0;
    assert!(wallpaper.reconcile(&config, || {}));
    assert!(wallpaper.into_background().is_none());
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
        prepare_preview(source.clone(), Some(&cache), |preview| {
            sender.send(preview).is_ok()
        })
        .unwrap();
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

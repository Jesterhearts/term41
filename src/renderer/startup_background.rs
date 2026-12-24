use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;
use renderer_sw41::StartupPresenter;

use crate::app_events::AppEvent;
use crate::app_events::WindowEventSender;

// One raw RGBA frame avoids image decompression on the window thread.
const MAX_SIDE: u32 = 1280;
const MAX_PREVIEW_WORKERS: usize = 4;
const CAPTURE_RETRY: Duration = Duration::from_millis(16);
const DECODER_RETRY: Duration = Duration::from_millis(100);

static PREVIEW_WORKERS: parking_lot::Mutex<PreviewWorkers> =
    parking_lot::Mutex::new(PreviewWorkers {
        queued: VecDeque::new(),
        running: 0,
    });

struct PreviewWorkers {
    queued: VecDeque<PreviewRequest>,
    running: usize,
}

struct PreviewRequest {
    path: PathBuf,
    events: WindowEventSender,
    sender: mpsc::Sender<StartupBackground>,
    canceled: Arc<AtomicBool>,
}

struct PendingPreview {
    result: mpsc::Receiver<StartupBackground>,
    canceled: Arc<AtomicBool>,
}

impl Drop for PendingPreview {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
        PREVIEW_WORKERS
            .lock()
            .queued
            .retain(|request| !Arc::ptr_eq(&self.canceled, &request.canceled));
    }
}

pub(crate) struct StartupBackground {
    pub(super) path: PathBuf,
    pub(super) playback: BackgroundPlayback,
    pub(super) preview: Option<Arc<BackgroundFrame>>,
}

pub(crate) struct StartupWallpaper {
    path: Option<PathBuf>,
    opacity: f32,
    pending: Option<PendingPreview>,
    background: Option<StartupBackground>,
    events: WindowEventSender,
}

impl StartupWallpaper {
    pub(crate) fn new(
        config: &config41::Config,
        events: WindowEventSender,
    ) -> Self {
        let path = enabled_path(config).map(Path::to_path_buf);
        Self {
            pending: prepare(path.as_deref(), events.clone()),
            path,
            opacity: config.background_opacity,
            background: None,
            events,
        }
    }

    pub(crate) fn reconcile(
        &mut self,
        config: &config41::Config,
    ) -> bool {
        let path = enabled_path(config);
        let changed = if self.path.as_deref() != path {
            self.path = path.map(Path::to_path_buf);
            // Discard the old request before queueing its replacement.
            drop(self.pending.take());
            self.pending = prepare(path, self.events.clone());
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
        let prepared = self
            .pending
            .as_ref()
            .and_then(|pending| pending.result.try_iter().last());
        let changed = settings_changed || prepared.is_some();
        if let Some(prepared) = prepared {
            self.background = Some(prepared);
        }
        if let Some(presenter) = presenter.filter(|_| changed) {
            if let Some(background) = &self.background {
                background.install(presenter, self.opacity);
            } else {
                presenter.painter_mut().set_background(None, 0.0, false);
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
    events: WindowEventSender,
) -> Option<PendingPreview> {
    if !cfg!(feature = "oxideav") {
        return None;
    }
    let path = path?.to_path_buf();
    let (sender, result) = mpsc::channel();
    let canceled = Arc::new(AtomicBool::new(false));
    let mut workers = PREVIEW_WORKERS.lock();
    // Each live window can queue one request. Closing the window or replacing
    // its wallpaper removes that request and cancels any in-flight wait.
    workers.queued.push_back(PreviewRequest {
        path,
        events,
        sender,
        canceled: canceled.clone(),
    });
    if workers.running < MAX_PREVIEW_WORKERS {
        match std::thread::Builder::new()
            .name("wallpaper-preview".into())
            .spawn(prepare_queued_previews)
        {
            Ok(_) => workers.running += 1,
            Err(error) => {
                tracing::warn!("Could not start wallpaper preview worker: {error}");
                if workers.running == 0 {
                    workers.queued.pop_back();
                    return None;
                }
            }
        }
    }
    Some(PendingPreview { result, canceled })
}

fn prepare_queued_previews() {
    loop {
        let request = {
            let mut workers = PREVIEW_WORKERS.lock();
            let Some(request) = workers.queued.pop_front() else {
                workers.running -= 1;
                return;
            };
            request
        };
        let PreviewRequest {
            path,
            events,
            sender,
            canceled,
        } = request;
        // Do not persist clipboard contents or cover a pasted wallpaper.
        if canceled.load(Ordering::Acquire)
            || super::pasted_background::find_pasted_background().is_some()
        {
            continue;
        }
        let cache = config41::cache_dir_path().map(|dir| dir.join("startup-v1.rgba"));
        if let Err(error) = prepare_preview(path, cache.as_deref(), &canceled, |background| {
            !canceled.load(Ordering::Acquire) && publish_preview(&sender, &events, background)
        }) {
            tracing::debug!("Could not prepare startup wallpaper: {error}");
        }
    }
}

fn publish_preview(
    pending: &mpsc::Sender<StartupBackground>,
    events: &WindowEventSender,
    background: StartupBackground,
) -> bool {
    let ready = background.preview.is_some();
    if pending.send(background).is_err() {
        return false;
    }
    if ready {
        events.send(AppEvent::StartupWallpaperReady);
    }
    true
}

impl StartupBackground {
    #[cfg(any(feature = "hardware-accelerated", all(test, feature = "oxideav")))]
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
        presenter.painter_mut().set_startup_background(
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
    canceled: &AtomicBool,
    mut publish: impl FnMut(StartupBackground) -> bool,
) -> io::Result<()> {
    let (playback, key, first) = loop {
        if canceled.load(Ordering::Acquire) {
            return Ok(());
        }
        let (capture, first) = mpsc::channel();
        match BackgroundPlayback::open_for_startup(&path, capture) {
            Ok((playback, key)) => break (playback, key, first),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(DECODER_RETRY);
            }
            Err(error) => return Err(error),
        }
    };
    if canceled.load(Ordering::Acquire) {
        return Ok(());
    }
    let preview = cache.and_then(|file| read_preview(file, key)).map(Arc::new);
    if preview.is_some() {
        publish(StartupBackground {
            path,
            playback,
            preview,
        });
        return Ok(());
    }
    // Let the renderer take over playback even if decoding has not finished.
    if !publish(StartupBackground {
        path: path.clone(),
        playback: playback.clone(),
        preview: None,
    }) {
        return Ok(());
    }
    let captured = wait_for_capture(&first, canceled);
    let captured_first = captured.is_some();
    let decoded = captured.or_else(|| playback.clone().first_frame_until_canceled(canceled));
    if canceled.load(Ordering::Acquire) {
        return Ok(());
    }
    let Some(preview) = decoded.and_then(|frame| frame.preview(MAX_SIDE)) else {
        return Ok(());
    };
    let preview = Arc::new(preview);
    if canceled.load(Ordering::Acquire)
        || !publish(StartupBackground {
            path,
            playback,
            preview: Some(preview.clone()),
        })
    {
        return Ok(());
    }
    // A shared decoder may already have advanced. Cache only a captured first
    // frame.
    if let Some(cache) = cache.filter(|_| captured_first && !canceled.load(Ordering::Acquire)) {
        save_preview(cache, key, &preview)?;
    }
    Ok(())
}

fn wait_for_capture(
    first: &mpsc::Receiver<Arc<BackgroundFrame>>,
    canceled: &AtomicBool,
) -> Option<Arc<BackgroundFrame>> {
    while !canceled.load(Ordering::Acquire) {
        match first.recv_timeout(CAPTURE_RETRY) {
            Ok(frame) => return Some(frame),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    None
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
        known_opaque: false,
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
fn cold_wallpaper_preview_wakes_the_window_once_it_can_paint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("video.webm");
    std::fs::write(
        &path,
        include_bytes!("../../image41/tests/fixtures/vp8-25fps.webm"),
    )
    .unwrap();
    let (sender, pending) = mpsc::channel();
    let (events, replies) = mpsc::channel();
    let events = WindowEventSender::Headless(events);
    let mut wallpaper = StartupWallpaper {
        path: Some(path.clone()),
        opacity: 0.5,
        pending: Some(PendingPreview {
            result: pending,
            canceled: Arc::new(AtomicBool::new(false)),
        }),
        background: None,
        events: events.clone(),
    };

    prepare_preview(path, None, &AtomicBool::new(false), |background| {
        let ready = background.preview.is_some();
        assert!(publish_preview(&sender, &events, background));
        if !ready {
            assert!(replies.try_recv().is_err());
            wallpaper.update(None, false);
            assert!(wallpaper.background.as_ref().unwrap().preview.is_none());
        }
        true
    })
    .unwrap();
    assert!(matches!(
        replies.try_recv(),
        Ok(AppEvent::StartupWallpaperReady)
    ));
    wallpaper.update(None, false);
    assert!(wallpaper.into_background().unwrap().preview.is_some());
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
    let canceled = Arc::new(AtomicBool::new(false));
    let mut config = config41::Config {
        background_image: Some(path.clone()),
        background_opacity: 0.6,
        ..Default::default()
    };
    let mut wallpaper = StartupWallpaper {
        path: Some(path.clone()),
        opacity: config.background_opacity,
        pending: Some(PendingPreview {
            result: pending,
            canceled: canceled.clone(),
        }),
        background: None,
        events: WindowEventSender::Headless(mpsc::channel().0),
    };
    let load = || {
        let (sender, receiver) = mpsc::channel();
        prepare_preview(path.clone(), None, &AtomicBool::new(false), |preview| {
            sender.send(preview).is_ok()
        })
        .unwrap();
        receiver.recv().unwrap()
    };
    assert!(sender.send(load()).is_ok());
    wallpaper.update(None, false);

    config.background_opacity = 0.3;
    assert!(wallpaper.reconcile(&config));
    assert_eq!(wallpaper.opacity, 0.3);
    assert!(wallpaper.background.as_ref().unwrap().matches(Some(&path)));

    let stale = load();
    config.background_image = Some(dir.path().join("new.webp"));
    assert!(wallpaper.reconcile(&config));
    assert!(canceled.load(Ordering::Acquire));
    assert!(sender.send(stale).is_err());
    wallpaper.update(None, true);
    assert!(wallpaper.background.is_none());

    wallpaper.background = Some(load());
    config.background_opacity = 0.0;
    assert!(wallpaper.reconcile(&config));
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
        prepare_preview(
            source.clone(),
            Some(&cache),
            &AtomicBool::new(false),
            |preview| sender.send(preview).is_ok(),
        )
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

#[cfg(test)]
#[test]
fn dropping_pending_preview_cancels_wait_even_with_a_live_capture_sender() {
    let canceled = Arc::new(AtomicBool::new(false));
    let (_sender, result) = mpsc::channel();
    let pending = PendingPreview {
        result,
        canceled: canceled.clone(),
    };
    let (capture, first) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        done.send(wait_for_capture(&first, &canceled).is_none())
            .unwrap();
    });

    started.recv().unwrap();
    drop(pending);
    let canceled_before_capture_disconnected = finished.recv_timeout(Duration::from_secs(2));
    drop(capture);
    worker.join().unwrap();
    assert_eq!(canceled_before_capture_disconnected, Ok(true));
}

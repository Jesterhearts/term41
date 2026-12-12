use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

mod upload;

pub use upload::BackgroundUpload;

static SOURCES: LazyLock<Mutex<HashMap<SourceKey, Weak<PlaybackLease>>>> =
    LazyLock::new(Mutex::default);
const DECODE_RETRY_INTERVAL: Duration = Duration::from_millis(16);
const MAX_SOURCE_BYTES: usize = 256 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 128 * 1024 * 1024;

/// Probe an encoded wallpaper using the same limits and decoder as playback.
pub fn supports_wallpaper(bytes: Arc<[u8]>) -> bool {
    if bytes.len() > MAX_SOURCE_BYTES {
        return false;
    }
    #[cfg(feature = "oxideav")]
    if is_animated_format(&bytes) {
        return crate::oxideav_decoder::FrameReader::open_shared(bytes).is_some();
    }
    crate::decode_static_rgba(&bytes, MAX_DECODED_BYTES).is_some()
}

pub struct BackgroundFrame {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Time to show this frame. A static image has no delay.
    pub delay: Option<Duration>,
}

/// A view of a shared decoder's current frame, with its own last-seen frame
/// number. The decoder only keeps the current frame and one upcoming frame,
/// so a slow view can skip frames without stalling playback.
pub struct BackgroundPlayback {
    source: Arc<PlaybackLease>,
    seen: u64,
    active: bool,
}

impl Clone for BackgroundPlayback {
    fn clone(&self) -> Self {
        let mut playback = Self::new(self.source.clone(), self.active);
        playback.seen = self.seen;
        playback
    }
}

impl Drop for BackgroundPlayback {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

impl BackgroundPlayback {
    fn new(
        source: Arc<PlaybackLease>,
        active: bool,
    ) -> Self {
        let mut playback = Self {
            source,
            seen: 0,
            active: false,
        };
        playback.set_active(active);
        playback
    }

    pub fn set_active(
        &mut self,
        active: bool,
    ) {
        if self.active == active {
            return;
        }
        let shared = &self.source.0;
        let mut state = shared.state.lock().unwrap();
        self.active = active;
        if active {
            state.active += 1;
            if state.active == 1 {
                state.next_frame_at = state
                    .remaining
                    .take()
                    .and_then(|delay| Instant::now().checked_add(delay));
                shared.changed.notify_all();
            }
        } else {
            state.active -= 1;
            if state.active == 0 {
                state.remaining = state
                    .next_frame_at
                    .take()
                    .map(|deadline| deadline.saturating_duration_since(Instant::now()));
                shared.changed.notify_all();
            }
        }
    }

    pub fn is_usable(&self) -> bool {
        self.source.is_usable()
    }

    /// Save a staged source while keeping its decoder available at the new
    /// path.
    pub fn rename_source(
        &self,
        staging: &Path,
        destination: &Path,
    ) -> io::Result<()> {
        let (_, file) = open_source_file(staging)?;
        let mut sources = SOURCES.lock().unwrap();
        std::fs::rename(staging, destination)?;
        let key = source_key(destination.canonicalize()?, &file)?;
        sources.insert(key, Arc::downgrade(&self.source));
        Ok(())
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_activity(path, false, true)
    }

    /// Start a new generation after an explicit replacement. Existing
    /// subscribers can keep showing the previous generation.
    pub fn reload(path: &Path) -> io::Result<Self> {
        Self::open_with_activity(path, true, true)
    }

    pub fn open_with_activity(
        path: &Path,
        reload: bool,
        active: bool,
    ) -> io::Result<Self> {
        open_playback(path, reload, active)
    }

    /// Join the current generation without starting a decoder on a cache miss.
    pub fn subscribe(path: &Path) -> Option<Self> {
        let (key, _) = open_source_file(path).ok()?;
        find_source(&SOURCES.lock().unwrap(), &key).map(|source| Self::new(source, true))
    }

    /// Get the current frame, waiting if the decoder has not published one yet.
    pub fn first_frame(&mut self) -> Option<Arc<BackgroundFrame>> {
        let shared = &self.source.0;
        let state = shared
            .changed
            .wait_while(shared.state.lock().unwrap(), |state| {
                state.frame.is_none() && !state.finished
            })
            .unwrap();
        take_new_frame(&state, &mut self.seen)
    }

    /// Wait for the first frame while letting a superseded loader release its
    /// subscription even when the decoder is still opening the image.
    pub fn first_frame_until_canceled(
        &mut self,
        canceled: &AtomicBool,
    ) -> Option<Arc<BackgroundFrame>> {
        let shared = &self.source.0;
        let mut state = shared.state.lock().unwrap();
        while !canceled.load(Ordering::Acquire) {
            if state.frame.is_some() || state.finished {
                return take_new_frame(&state, &mut self.seen);
            }
            (state, _) = shared
                .changed
                .wait_timeout(state, DECODE_RETRY_INTERVAL)
                .unwrap();
        }
        None
    }

    /// Return the current frame if it has changed, without waiting for
    /// decoding.
    pub fn advance(&mut self) -> Option<Arc<BackgroundFrame>> {
        if !self.active {
            return None;
        }
        take_new_frame(&self.source.0.state.lock().unwrap(), &mut self.seen)
    }

    pub fn next_frame_in(&self) -> Option<Duration> {
        if !self.active {
            return None;
        }
        let state = self.source.0.state.lock().unwrap();
        if self.seen != state.sequence {
            return Some(Duration::ZERO);
        }
        if state.finished
            || state
                .frame
                .as_ref()
                .is_some_and(|frame| frame.delay.is_none())
        {
            return None;
        }
        Some(
            state
                .next_frame_at
                .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                .unwrap_or(DECODE_RETRY_INTERVAL),
        )
    }
}

#[derive(Eq, Hash, PartialEq)]
struct SourceKey {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

fn open_source_file(path: &Path) -> io::Result<(SourceKey, File)> {
    let path = path.canonicalize()?;
    if !path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(&path)?;
    let key = source_key(path, &file)?;
    Ok((key, file))
}

fn source_key(
    path: PathBuf,
    file: &File,
) -> io::Result<SourceKey> {
    // Use the opened file's metadata so an atomic replacement cannot key the
    // decoder on one file while the worker reads a different file.
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(SourceKey {
        path,
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
        #[cfg(not(unix))]
        created: metadata.created().ok(),
    })
}

#[derive(Default)]
struct SharedFrames {
    state: Mutex<FrameState>,
    changed: Condvar,
}

#[derive(Default)]
struct FrameState {
    frame: Option<Arc<BackgroundFrame>>,
    sequence: u64,
    next_frame_at: Option<Instant>,
    remaining: Option<Duration>,
    active: usize,
    finished: bool,
}

// All subscribers share one lease through an Arc. The last subscriber or
// the worker's separate lease can end playback.
struct PlaybackLease(Arc<SharedFrames>);

impl PlaybackLease {
    fn is_usable(&self) -> bool {
        let state = self.0.state.lock().unwrap();
        !state.finished || state.frame.is_some()
    }
}

impl Drop for PlaybackLease {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().finished = true;
        self.0.changed.notify_all();
    }
}

fn find_source(
    sources: &HashMap<SourceKey, Weak<PlaybackLease>>,
    key: &SourceKey,
) -> Option<Arc<PlaybackLease>> {
    let source = sources.get(key)?.upgrade()?;
    source.is_usable().then_some(source)
}

fn open_playback(
    path: &Path,
    reload: bool,
    active: bool,
) -> io::Result<BackgroundPlayback> {
    let (key, file) = open_source_file(path)?;
    let mut sources = SOURCES.lock().unwrap();
    sources.retain(|_, source| source.strong_count() != 0);
    if !reload && let Some(source) = find_source(&sources, &key) {
        return Ok(BackgroundPlayback::new(source, active));
    }

    let shared = Arc::new(SharedFrames::default());
    let source = Arc::new(PlaybackLease(shared.clone()));
    let playback = BackgroundPlayback::new(source.clone(), active);
    let worker = PlaybackLease(shared);
    let path = key.path.clone();
    std::thread::Builder::new()
        .name("bg-decoder".into())
        .spawn(move || decode_background(worker, file, &path))?;
    sources.insert(key, Arc::downgrade(&source));
    Ok(playback)
}

fn take_new_frame(
    state: &FrameState,
    seen: &mut u64,
) -> Option<Arc<BackgroundFrame>> {
    if *seen == state.sequence {
        return None;
    }
    *seen = state.sequence;
    state.frame.clone()
}

fn publish_frame(
    shared: &SharedFrames,
    frame: BackgroundFrame,
) -> bool {
    let mut state = shared.state.lock().unwrap();
    loop {
        if state.finished {
            return false;
        }
        if state.frame.is_some() && state.active == 0 {
            state = shared.changed.wait(state).unwrap();
        } else if let Some(wait) = state
            .next_frame_at
            .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
        {
            (state, _) = shared.changed.wait_timeout(state, wait).unwrap();
        } else {
            break;
        }
    }
    if state.active == 0 {
        state.remaining = frame.delay;
    } else {
        state.next_frame_at = frame
            .delay
            .and_then(|delay| Instant::now().checked_add(delay));
    }
    state.frame = Some(Arc::new(frame));
    state.sequence += 1;
    shared.changed.notify_all();
    true
}

#[cfg(feature = "oxideav")]
fn wait_for_active_view(shared: &SharedFrames) -> bool {
    !shared
        .changed
        .wait_while(shared.state.lock().unwrap(), |state| {
            state.active == 0 && !state.finished
        })
        .unwrap()
        .finished
}

fn decode_background(
    worker: PlaybackLease,
    file: File,
    path: &Path,
) {
    let mut bytes = Vec::new();
    let mut input = file.take((MAX_SOURCE_BYTES + 1) as u64);
    let mut chunk = [0; 64 * 1024];
    while !worker.0.state.lock().unwrap().finished {
        match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                log::warn!("background image: cannot read {}: {error}", path.display());
                return;
            }
        }
    }
    drop(input);
    if worker.0.state.lock().unwrap().finished {
        return;
    }
    if bytes.len() > MAX_SOURCE_BYTES {
        log::warn!(
            "background image: {} exceeds the source size limit",
            path.display()
        );
        return;
    }

    #[cfg(feature = "oxideav")]
    if is_animated_format(&bytes) {
        let Some(mut reader) = crate::oxideav_decoder::FrameReader::open(bytes) else {
            return;
        };
        let (width, height) = (reader.width, reader.height);
        let Some((pixels, delay)) = reader.next_frame() else {
            return;
        };
        let second = reader.next_frame();
        let first = BackgroundFrame {
            pixels,
            width,
            height,
            delay: second.as_ref().map(|_| delay.max(Duration::from_millis(1))),
        };
        if !publish_frame(&worker.0, first) || second.is_none() {
            return;
        }
        let mut next = second;
        while let Some((pixels, delay)) = next {
            let frame = BackgroundFrame {
                pixels,
                width,
                height,
                delay: Some(delay.max(Duration::from_millis(1))),
            };
            if !publish_frame(&worker.0, frame) || !wait_for_active_view(&worker.0) {
                return;
            }
            next = reader.next_frame_looping();
        }
        log::warn!(
            "background image: could not continue decoding {}",
            path.display()
        );
        return;
    }

    let Some((width, height, pixels)) = crate::decode_static_rgba(&bytes, MAX_DECODED_BYTES) else {
        log::warn!("background image: could not decode {}", path.display());
        return;
    };
    publish_frame(
        &worker.0,
        BackgroundFrame {
            pixels,
            width,
            height,
            delay: None,
        },
    );
}

#[cfg(any(feature = "oxideav", test))]
fn is_animated_format(bytes: &[u8]) -> bool {
    infer::get(bytes).is_some_and(|kind| crate::is_animated_mime(kind.mime_type()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use std::time::Instant;

    use super::BackgroundFrame;
    use super::BackgroundPlayback;
    use super::DECODE_RETRY_INTERVAL;
    use super::PlaybackLease;
    use super::SharedFrames;
    use super::is_animated_format;
    use super::publish_frame;

    #[cfg(feature = "oxideav")]
    #[test]
    fn only_gifs_with_multiple_frames_schedule_animation() {
        use base64::Engine;

        let single = "R0lGODlhAgACAIEAAP8AAAAAAAAAAAAAACH/\
                      C05FVFNDQVBFMi4wAwEAAAAh+QQAGQAAACwAAAAAAgACAAAIBgABCAQQEAA7";
        let multiple = "R0lGODlhAgACAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAGQAAACwAAAAAAgACAAAIBgABCAQQEAAh+QQBGQABACwAAAAAAgACAIEAAP8AAAAAAAAAAAAIBgABCAQQEAA7";
        for (encoded, animated) in [(single, false), (multiple, true)] {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            assert!(super::supports_wallpaper(bytes.clone().into()));
            let path = std::env::temp_dir().join(format!(
                "term41-wallpaper-{}-{animated}.gif",
                std::process::id()
            ));
            std::fs::write(&path, bytes).unwrap();
            let mut playback = BackgroundPlayback::open(&path).unwrap();
            let first = playback.first_frame().unwrap();
            assert_eq!(first.delay.is_some(), animated);
            assert_eq!(playback.next_frame_in().is_some(), animated);
            #[cfg(target_os = "linux")]
            if animated {
                let source_path = path.canonicalize().unwrap();
                assert!(
                    std::fs::read_dir("/proc/self/fd")
                        .unwrap()
                        .filter_map(Result::ok)
                        .filter_map(|fd| fd.path().read_link().ok())
                        .all(|target| target != source_path)
                );
            }
            std::fs::remove_file(path).unwrap();
            if animated {
                let shared = &playback.source.0;
                let (state, _) = shared
                    .changed
                    .wait_timeout_while(
                        shared.state.lock().unwrap(),
                        Duration::from_secs(5),
                        |state| state.sequence == playback.seen && !state.finished,
                    )
                    .unwrap();
                assert!(state.sequence > playback.seen);
                drop(state);
                assert!(playback.advance().is_some());
            }
        }
    }

    #[cfg(feature = "oxideav")]
    #[test]
    fn a_saved_animation_shares_its_decoder_until_the_file_is_replaced() {
        use base64::Engine;

        let dir =
            std::env::temp_dir().join(format!("term41-saved-wallpaper-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let staging = dir.join("staged.image");
        let saved = dir.join("saved.image");
        let bytes = base64::engine::general_purpose::STANDARD.decode(
            "R0lGODlhAgACAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAGQAAACwAAAAAAgACAAAIBgABCAQQEAAh+QQBGQABACwAAAAAAgACAIEAAP8AAAAAAAAAAAAIBgABCAQQEAA7"
        ).unwrap();
        std::fs::write(&staging, &bytes).unwrap();
        let mut playback = BackgroundPlayback::open(&staging).unwrap();
        assert!(playback.first_frame().unwrap().delay.is_some());
        playback.rename_source(&staging, &saved).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), bytes);
        let second = BackgroundPlayback::open(&saved).unwrap();
        assert!(Arc::ptr_eq(&playback.source, &second.source));

        std::fs::write(&staging, &bytes).unwrap();
        std::fs::rename(&staging, &saved).unwrap();
        let replacement = BackgroundPlayback::open(&saved).unwrap();
        assert!(!Arc::ptr_eq(&playback.source, &replacement.source));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_static_opens_share_pixels_and_reload_starts_a_new_generation() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../resources/icon.png"
        ));
        assert!(BackgroundPlayback::subscribe(path).is_none());
        let barrier = Barrier::new(2);
        let mut original = std::thread::scope(|scope| {
            let another = scope.spawn(|| {
                barrier.wait();
                BackgroundPlayback::open(path).unwrap()
            });
            barrier.wait();
            let mut first = BackgroundPlayback::open(path).unwrap();
            let mut second = another.join().unwrap();
            assert!(Arc::ptr_eq(
                &first.first_frame().unwrap(),
                &second.first_frame().unwrap()
            ));
            first
        });

        // The worker has exited, but the original window still owns its frame.
        let shared = &original.source.0;
        drop(
            shared
                .changed
                .wait_while(shared.state.lock().unwrap(), |state| !state.finished)
                .unwrap(),
        );
        assert!(original.next_frame_in().is_none());
        let mut before_reload = BackgroundPlayback::subscribe(path).unwrap();
        let old_frame = before_reload.first_frame().unwrap();
        let mut reopened = BackgroundPlayback::open(path).unwrap();
        assert!(Arc::ptr_eq(&old_frame, &reopened.first_frame().unwrap()));

        let mut reloaded = BackgroundPlayback::reload(path).unwrap();
        let mut after_reload = BackgroundPlayback::open(path).unwrap();
        let new_frame = reloaded.first_frame().unwrap();
        assert!(!Arc::ptr_eq(&old_frame, &new_frame));
        assert!(Arc::ptr_eq(
            &new_frame,
            &after_reload.first_frame().unwrap()
        ));
        assert!(original.advance().is_none());
    }

    #[test]
    fn canceling_a_first_frame_wait_keeps_the_other_subscriber_connected() {
        let shared = Arc::new(SharedFrames::default());
        let source = Arc::new(PlaybackLease(shared.clone()));
        let mut canceled = BackgroundPlayback::new(source.clone(), true);
        let mut retained = BackgroundPlayback::new(source, true);

        assert!(
            canceled
                .first_frame_until_canceled(&AtomicBool::new(true))
                .is_none()
        );
        drop(canceled);
        assert!(publish_frame(
            &shared,
            BackgroundFrame {
                pixels: vec![255, 0, 0, 255],
                width: 1,
                height: 1,
                delay: None,
            },
        ));
        assert_eq!(retained.first_frame().unwrap().pixels, [255, 0, 0, 255]);
        drop(retained);
        assert!(shared.state.lock().unwrap().finished);
    }

    #[test]
    fn playback_stops_waiting_if_the_decoder_exits_without_a_frame() {
        let shared = Arc::new(SharedFrames::default());
        let mut playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), true);
        let worker = PlaybackLease(shared);
        assert_eq!(playback.next_frame_in(), Some(DECODE_RETRY_INTERVAL));
        drop(worker);
        assert!(playback.first_frame().is_none());
        assert!(playback.next_frame_in().is_none());
    }

    #[test]
    fn new_and_slow_subscribers_pick_up_the_current_animation_frame() {
        let shared = Arc::new(SharedFrames::default());
        let source = Arc::new(PlaybackLease(shared.clone()));
        let mut slow = BackgroundPlayback::new(source.clone(), true);

        for pixel in [120, 180, 240] {
            assert!(publish_frame(&shared, test_frame(pixel, Duration::ZERO)));
        }
        let mut newcomer = BackgroundPlayback::new(source, true);
        let latest = newcomer.first_frame().unwrap();
        assert_eq!(latest.pixels[0], 240);
        assert!(Arc::ptr_eq(&latest, &slow.advance().unwrap()));
        assert!(slow.advance().is_none());
    }

    #[test]
    fn oversized_animation_uploads_only_new_playback_frames() {
        let shared = Arc::new(SharedFrames::default());
        let mut playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), true);
        let mut upload = super::BackgroundUpload::new((9, 1), 4).unwrap();
        for color in [[240, 0, 0, 255], [0, 240, 0, 255]] {
            assert!(publish_frame(
                &shared,
                BackgroundFrame {
                    pixels: color.repeat(9),
                    width: 9,
                    height: 1,
                    delay: Some(Duration::ZERO),
                }
            ));
            let frame = playback.advance().unwrap();
            assert_eq!(
                upload.premultiplied_pixels(&frame).unwrap(),
                color.repeat(4)
            );
            assert_eq!(frame.pixels, color.repeat(9));
            assert!(playback.advance().is_none());
        }
    }

    #[test]
    fn animation_respects_frame_delay_and_delivers_the_last_frame_on_exit() {
        let shared = Arc::new(SharedFrames::default());
        let mut playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), true);
        let worker = PlaybackLease(shared);
        let start = Instant::now();
        let delay = Duration::from_millis(25);
        assert!(publish_frame(&worker.0, test_frame(120, delay)));
        assert_eq!(playback.first_frame().unwrap().pixels[0], 120);
        assert!(publish_frame(&worker.0, test_frame(240, delay)));
        assert!(start.elapsed() >= delay);
        drop(worker);

        assert_eq!(playback.next_frame_in(), Some(Duration::ZERO));
        assert_eq!(playback.advance().unwrap().pixels[0], 240);
        assert!(playback.next_frame_in().is_none());
    }

    #[test]
    fn animation_stops_after_the_last_subscriber_leaves() {
        let shared = Arc::new(SharedFrames::default());
        let playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), true);
        assert!(publish_frame(
            &shared,
            test_frame(120, Duration::from_secs(60))
        ));
        drop(playback);
        assert!(!publish_frame(
            &shared,
            test_frame(240, Duration::from_secs(60))
        ));
    }

    #[cfg(feature = "oxideav")]
    #[test]
    fn hidden_animation_keeps_its_frame_and_resumes_without_the_file() {
        let file = std::env::temp_dir().join(format!("term41-hidden-{}.webm", std::process::id()));
        std::fs::write(&file, include_bytes!("../tests/fixtures/vp8-25fps.webm")).unwrap();
        let mut hidden = BackgroundPlayback::open_with_activity(&file, false, false).unwrap();
        let first = hidden.first_frame().unwrap();
        assert!(first.delay.is_some());
        assert_eq!(hidden.next_frame_in(), None);
        std::fs::remove_file(file).unwrap();

        let shared = hidden.source.0.clone();
        assert_no_new_frame(&shared, 1);
        let mut visible = hidden.clone();
        visible.set_active(true);
        assert_eq!(hidden.next_frame_in(), None);
        wait_for_new_frame(&shared, 1);
        assert!(hidden.advance().is_none());
        drop(visible);
        let paused = shared.state.lock().unwrap().sequence;
        assert_no_new_frame(&shared, paused);
        hidden.set_active(true);
        assert!(hidden.advance().is_some());
        wait_for_new_frame(&shared, paused);
    }

    #[cfg(feature = "oxideav")]
    fn assert_no_new_frame(
        shared: &SharedFrames,
        sequence: u64,
    ) {
        let (state, timeout) = shared
            .changed
            .wait_timeout_while(
                shared.state.lock().unwrap(),
                Duration::from_millis(120),
                |state| state.sequence == sequence && !state.finished,
            )
            .unwrap();
        assert!(timeout.timed_out());
        assert_eq!(state.sequence, sequence);
    }

    #[cfg(feature = "oxideav")]
    fn wait_for_new_frame(
        shared: &SharedFrames,
        sequence: u64,
    ) -> u64 {
        let (state, _) = shared
            .changed
            .wait_timeout_while(
                shared.state.lock().unwrap(),
                Duration::from_secs(5),
                |state| state.sequence == sequence && !state.finished,
            )
            .unwrap();
        assert!(state.sequence > sequence);
        state.sequence
    }

    #[test]
    fn dropping_the_last_hidden_view_wakes_a_paused_worker() {
        let shared = Arc::new(SharedFrames::default());
        let mut view = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), false);
        assert!(publish_frame(
            &shared,
            test_frame(20, Duration::from_secs(60))
        ));
        assert!(view.first_frame().is_some());
        let worker = shared.clone();
        let (complete, finished) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            complete
                .send(publish_frame(&worker, test_frame(40, Duration::ZERO)))
                .unwrap();
        });
        assert!(matches!(
            finished.recv_timeout(Duration::from_millis(25)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(view);
        assert!(!finished.recv_timeout(Duration::from_secs(5)).unwrap());
        thread.join().unwrap();
    }

    fn test_frame(
        pixel: u8,
        delay: Duration,
    ) -> BackgroundFrame {
        BackgroundFrame {
            pixels: vec![pixel, 0, 0, 255],
            width: 1,
            height: 1,
            delay: Some(delay),
        }
    }

    #[test]
    fn sniffs_gif_as_animated() {
        // GIF magic: "GIF89a" / "GIF87a".
        assert!(is_animated_format(b"GIF89a\x00\x00"));
        assert!(is_animated_format(b"GIF87a\x00\x00"));
    }

    #[test]
    fn sniffs_video_as_animated() {
        // Minimal ftyp box header for MP4/MOV.
        let mut ftyp = vec![0u8; 12];
        ftyp[3] = 12; // box size
        ftyp[4..8].copy_from_slice(b"ftyp");
        ftyp[8..12].copy_from_slice(b"isom");
        assert!(is_animated_format(&ftyp));

        // infer needs the EBML document type and enough bytes to sniff the
        // header.
        for header in [
            b"\x1A\x45\xDF\xA3\x87\x42\x82\x84webm".as_slice(),
            b"\x1A\x45\xDF\xA3\x8B\x42\x82\x88matroska".as_slice(),
        ] {
            let mut ebml = header.to_vec();
            ebml.resize(512, 0);
            assert!(is_animated_format(&ebml));
        }
    }

    #[test]
    fn png_not_treated_as_animated() {
        let png_magic = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];
        assert!(!is_animated_format(&png_magic));
    }
}

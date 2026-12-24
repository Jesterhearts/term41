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
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::SystemTime;

use arrayvec::ArrayVec;
use atomic_refcell::AtomicRef;
use atomic_refcell::AtomicRefCell;
use atomic_refcell::AtomicRefMut;
use utils41::Instant;

use super::BackgroundFrame;
#[cfg(test)]
use super::BackgroundUpload;
use crate::DEFAULT_MEDIA_BUDGET_BYTES;

static SOURCES: LazyLock<Mutex<HashMap<SourceKey, Weak<PlaybackLease>>>> =
    LazyLock::new(Mutex::default);
const DECODE_RETRY_INTERVAL: Duration = Duration::from_millis(16);
/// Maximum encoded size accepted by wallpaper playback.
pub const MAX_SOURCE_BYTES: usize = 256 * 1024 * 1024;
const MAX_STARTUP_DECODES: usize = 4;
static STARTUP_DECODES: AtomicUsize = AtomicUsize::new(0);
// Reopening a looping H.264 stream can take over 150 ms before the first
// picture is ready. Allow about 267 ms at 30 fps, subject to the byte cap.
const MAX_AHEAD_FRAMES: usize = 8;
// Current frame, decode-ahead, and one spare for a stalled upload.
const SLOT_COUNT: usize = MAX_AHEAD_FRAMES + 2;
#[cfg(feature = "oxideav")]
const MAX_AHEAD_BYTES: usize = 128 * 1024 * 1024;

/// A view of a shared decoder's current frame, with its own last-seen frame
/// number. Views share a bounded ring of upcoming frames and skip missed
/// frames without stalling each other.
pub struct BackgroundPlayback {
    source: Arc<PlaybackLease>,
    subscription: Arc<()>,
    seen: u64,
    active: bool,
}

/// Identifies a decoder generation across file renames without keeping it
/// alive.
pub struct BackgroundSource(Weak<PlaybackLease>);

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
    pub fn source(&self) -> BackgroundSource {
        BackgroundSource(Arc::downgrade(&self.source))
    }

    pub fn shares_source(
        &self,
        source: &BackgroundSource,
    ) -> bool {
        Arc::as_ptr(&self.source) == source.0.as_ptr()
    }

    /// Sequence of the last frame returned to this view, or zero before the
    /// first read.
    pub fn last_sequence(&self) -> u64 {
        self.seen
    }

    fn new(
        source: Arc<PlaybackLease>,
        active: bool,
    ) -> Self {
        let mut playback = Self {
            source,
            subscription: Arc::new(()),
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
                shared.publish(&state);
            }
        } else {
            if Arc::weak_count(&self.subscription) != 0 {
                shared
                    .waiters
                    .lock()
                    .unwrap()
                    .retain(|(view, _)| view.as_ptr() != Arc::as_ptr(&self.subscription));
            }
            if state.active == 1 {
                let now = Instant::now();
                state.present_due(now);
                state.remaining = state
                    .next_frame_at
                    .take()
                    .map(|deadline| deadline.saturating_duration_since(now));
            }
            state.active -= 1;
            if state.active == 0 {
                shared.publish(&state);
            }
        }
    }

    pub fn is_usable(&self) -> bool {
        self.source.is_usable()
    }

    /// Save the current staged generation and keep its decoder available at
    /// the new path. The staging path must name this source directly.
    pub fn rename_source(
        &self,
        staging: &Path,
        destination: &Path,
    ) -> io::Result<()> {
        let (staged_key, file) = open_source_file(staging)?;
        if !SOURCES
            .lock()
            .unwrap()
            .get(&staged_key)
            .is_some_and(|source| source.as_ptr() == Arc::as_ptr(&self.source))
        {
            return Err(io::Error::other("staged wallpaper source changed"));
        }
        // The decoder follows symlinks, but rename moves the directory entry.
        if !staging.symlink_metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged wallpaper must be a regular file",
            ));
        }
        std::fs::rename(staging, destination)?;
        // A rename can change the file's metadata, and the staging path could
        // have been replaced after we opened it. Check the destination against
        // the verified open file before sharing the decoder.
        let (key, _) = open_source_file(destination)?;
        if key != source_key(key.path.clone(), &file)? {
            return Err(io::Error::other("saved wallpaper source changed"));
        }
        register_renamed_source(key, &self.source);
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
        open_playback(path, reload, active, None).map(|(playback, _)| playback)
    }

    /// Start decoding without starting the clock. The cache key describes the
    /// opened file, even if the path is replaced while the decoder starts.
    /// A new decoder sends its first animated frame before advancing. Joining
    /// an existing decoder disconnects the receiver instead of caching a later
    /// frame. Returns `WouldBlock` when too many startup decoders are still
    /// opening media.
    pub fn open_for_startup(
        path: &Path,
        first: mpsc::Sender<Arc<BackgroundFrame>>,
    ) -> io::Result<(Self, u64)> {
        open_playback(path, false, false, Some(first))
    }

    /// Join the current generation without starting a decoder on a cache miss.
    pub fn subscribe(path: &Path) -> Option<Self> {
        let (key, _) = open_source_file(path).ok()?;
        loop {
            let source = SOURCES.lock().unwrap().get(&key)?.upgrade()?;
            if *source.0.started.wait() {
                return source.is_usable().then(|| Self::new(source, true));
            }
            // A failed reload can restore the previous generation.
        }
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
        shared.current_frame(&state, &mut self.seen)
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
                return shared.current_frame(&state, &mut self.seen);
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
        self.advance_borrowed().as_deref().cloned()
    }

    /// Sample a published frame without activating playback, waiting for the
    /// decoder, or consuming the first frame of the live renderer.
    pub fn snapshot(&self) -> Option<Arc<BackgroundFrame>> {
        let shared = &self.source.0;
        shared
            .read_frame(&shared.schedule(), &mut 0)
            .as_deref()
            .cloned()
    }

    /// Pin just the selected slot while uploading its pixels. Drop the guard
    /// after upload so the decoder can reuse the storage.
    pub fn advance_borrowed(&mut self) -> Option<AtomicRef<'_, Arc<BackgroundFrame>>> {
        self.advance_numbered().map(|(_, frame)| frame)
    }

    /// Return the sequence with the pinned pixels so shared uploaders can
    /// reject stale frames.
    pub fn advance_numbered(&mut self) -> Option<(u64, AtomicRef<'_, Arc<BackgroundFrame>>)> {
        if !self.active {
            return None;
        }
        let shared = &self.source.0;
        let frame = shared.read_frame(&shared.schedule(), &mut self.seen)?;
        Some((self.seen, frame))
    }

    pub fn next_frame_in(&self) -> Option<Duration> {
        self.frame_wait(false)
    }

    /// Like `next_frame_in`, but unpark this thread if a starved decoder
    /// recovers before the retry timeout. Each view has one waiting thread.
    pub fn next_frame_or_wake(&self) -> Option<Duration> {
        self.frame_wait(true)
    }

    fn frame_wait(
        &self,
        wake: bool,
    ) -> Option<Duration> {
        if !self.active {
            return None;
        }
        let snapshot = self.source.0.schedule();
        let now = Instant::now();
        let current = snapshot.current_at(now);
        if self.seen != current.sequence {
            return Some(Duration::ZERO);
        }
        if (snapshot.finished && current.offset == snapshot.upcoming.len())
            || current.frame.is_some_and(|frame| frame.delay.is_none())
        {
            return None;
        }
        if let Some(wait) = current
            .next_frame_at
            .and_then(|at| at.checked_duration_since(now))
        {
            return Some(wait);
        }
        if wake {
            let shared = &self.source.0;
            let mut waiters = shared.waiters.lock().unwrap();
            // The publisher installs the schedule before draining waiters.
            // Recheck under the same lock so a racing publication cannot be
            // lost.
            let latest = shared.schedule();
            if latest.finished || latest.current_at(Instant::now()).sequence != self.seen {
                return self.next_frame_in();
            }
            waiters.retain(|(view, _)| view.as_ptr() != Arc::as_ptr(&self.subscription));
            waiters.push((Arc::downgrade(&self.subscription), std::thread::current()));
        }
        Some(DECODE_RETRY_INTERVAL)
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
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
    started: OnceLock<bool>,
    finished: AtomicBool,
    #[cfg(test)]
    paused: Option<std::sync::mpsc::Sender<()>>,
    waiters: Mutex<Vec<(Weak<()>, std::thread::Thread)>>,
    changed: Condvar,
    slots: [AtomicRefCell<Slot>; SLOT_COUNT],
    schedules: [AtomicRefCell<FrameState>; 3],
    head: AtomicUsize,
}

#[derive(Default)]
struct Slot {
    sequence: u64,
    frame: Option<Arc<BackgroundFrame>>,
}

#[derive(Clone, Copy)]
struct ScheduledFrame {
    slot: usize,
    delay: Option<Duration>,
}

fn frame_lateness(
    now: Instant,
    end: Instant,
    budget: Duration,
) -> Duration {
    if now >= end {
        budget.saturating_add(now - end)
    } else {
        budget.saturating_sub(end - now)
    }
}

impl SharedFrames {
    fn wake_waiters(&self) {
        for (_, thread) in self.waiters.lock().unwrap().drain(..) {
            thread.unpark();
        }
    }

    // The state mutex serializes publishers. Readers borrow a schedule only
    // long enough to copy its indices and timing, never during an upload.
    fn publish(
        &self,
        state: &FrameState,
    ) {
        let head = self.head.load(Ordering::Relaxed);
        loop {
            for offset in 1..self.schedules.len() {
                let index = (head + offset) % self.schedules.len();
                if let Ok(mut target) = self.schedules[index].try_borrow_mut() {
                    *target = state.clone();
                    drop(target);
                    self.head.store(index, Ordering::Release);
                    self.changed.notify_all();
                    return;
                }
            }
            std::thread::yield_now();
        }
    }

    fn schedule(&self) -> FrameState {
        // Only unpublished schedules are writable. A conflict means the
        // head moved, so read its replacement rather than inventing a redraw.
        loop {
            let index = self.head.load(Ordering::Acquire);
            if let Ok(schedule) = self.schedules[index].try_borrow()
                && self.head.load(Ordering::Acquire) == index
            {
                return schedule.clone();
            }
            std::hint::spin_loop();
        }
    }

    fn current_frame(
        &self,
        state: &FrameState,
        seen: &mut u64,
    ) -> Option<Arc<BackgroundFrame>> {
        let mut sequence = 0;
        let frame = self.read_frame(state, &mut sequence)?;
        *seen = sequence;
        Some(frame.clone())
    }

    fn read_frame<'a>(
        &'a self,
        state: &FrameState,
        seen: &mut u64,
    ) -> Option<AtomicRef<'a, Arc<BackgroundFrame>>> {
        let now = Instant::now();
        let current = state.current_at(now);
        if current.sequence == *seen {
            return None;
        }
        let frame = current.frame?;
        let slot = self.slots[frame.slot].try_borrow().ok()?;
        // The decoder can retire and reuse a slot between the two borrows.
        if slot.sequence != current.sequence {
            return None;
        }
        if *seen != 0
            && let Some(delay) = frame.delay
            && let Some(end) = current.next_frame_at
        {
            log::trace!(
                target: "term41_pacing",
                "background sequence={} skipped={} budget_us={} late_us={}",
                current.sequence,
                current.sequence.saturating_sub(*seen).saturating_sub(1),
                delay.as_micros(),
                frame_lateness(now, end, delay).as_micros()
            );
        }
        *seen = current.sequence;
        Some(AtomicRef::map(slot, |entry| {
            entry.frame.as_ref().expect("published frame")
        }))
    }

    fn claim(
        &self,
        state: &FrameState,
        count: usize,
    ) -> Option<WriteSlot<'_>> {
        // Keep the last slot in reserve. A large frame can cost 128 MiB,
        // so only allocate the spare if a reader pins an older frame.
        let normal = count - 1;
        let start = state
            .upcoming
            .last()
            .or(state.frame.as_ref())
            .map_or(0, |f| f.slot + 1);
        let mut retained = None;
        for offset in 0..count {
            let index = if offset == normal {
                normal
            } else {
                (start + offset) % normal
            };
            if state
                .frame
                .iter()
                .chain(&state.upcoming)
                .any(|f| f.slot == index)
            {
                continue;
            }
            let Ok(mut slot) = self.slots[index].try_borrow_mut() else {
                continue;
            };
            // Prefer recycling pixels, but a subscriber's owned frame must
            // never hold a retired slot. Save one as a fallback.
            if let Some(frame) = &mut slot.frame
                && Arc::get_mut(frame).is_none()
            {
                retained.get_or_insert(WriteSlot { index, slot });
                continue;
            }
            // A failed decode must not leave an old sequence pointing at
            // storage that has already been taken for reuse.
            slot.sequence = 0;
            return Some(WriteSlot { index, slot });
        }
        let mut target = retained?;
        target.slot.sequence = 0;
        target.slot.frame = None;
        Some(target)
    }
}

struct WriteSlot<'a> {
    index: usize,
    slot: AtomicRefMut<'a, Slot>,
}

#[derive(Clone, Default)]
struct FrameState {
    frame: Option<ScheduledFrame>,
    upcoming: ArrayVec<ScheduledFrame, MAX_AHEAD_FRAMES>,
    sequence: u64,
    next_frame_at: Option<Instant>,
    remaining: Option<Duration>,
    active: usize,
    finished: bool,
}

struct CurrentFrame {
    frame: Option<ScheduledFrame>,
    sequence: u64,
    offset: usize,
    next_frame_at: Option<Instant>,
}

impl FrameState {
    fn present(
        &mut self,
        frame: ScheduledFrame,
        start: Instant,
    ) {
        if self.active == 0 {
            self.remaining = frame.delay;
            self.next_frame_at = None;
        } else {
            self.next_frame_at = frame.delay.and_then(|delay| start.checked_add(delay));
        }
        self.frame = Some(frame);
        self.sequence += 1;
    }

    fn current_at(
        &self,
        now: Instant,
    ) -> CurrentFrame {
        let mut current = CurrentFrame {
            frame: self.frame,
            sequence: self.sequence,
            offset: 0,
            next_frame_at: self.next_frame_at,
        };
        // Keep the media clock anchored to deadlines, even after a late redraw.
        for frame in &self.upcoming {
            let Some(deadline) = current.next_frame_at.filter(|&at| at <= now) else {
                break;
            };
            current.frame = Some(*frame);
            current.sequence += 1;
            current.offset += 1;
            current.next_frame_at = frame.delay.and_then(|delay| deadline.checked_add(delay));
        }
        current
    }

    fn present_due(
        &mut self,
        now: Instant,
    ) {
        let current = self.current_at(now);
        if current.offset > 0 {
            let offset = current.offset;
            let next_frame_at = current.next_frame_at;
            self.sequence = current.sequence;
            self.next_frame_at = next_frame_at;
            self.frame = self.upcoming.drain(..offset).next_back();
        }
    }
}

// All subscribers share one lease through an Arc. The last subscriber or
// the worker's separate lease can end playback.
struct PlaybackLease(Arc<SharedFrames>);

struct StartupDecode<'a> {
    decoding: &'a AtomicUsize,
    #[cfg(feature = "oxideav")]
    first: mpsc::Sender<Arc<BackgroundFrame>>,
}

impl<'a> StartupDecode<'a> {
    fn begin(
        decoding: &'a AtomicUsize,
        first: mpsc::Sender<Arc<BackgroundFrame>>,
    ) -> io::Result<Self> {
        // Count the actual decoder until its first frame, even if every
        // preview worker has stopped waiting for it.
        decoding
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_STARTUP_DECODES).then_some(count + 1)
            })
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        #[cfg(not(feature = "oxideav"))]
        drop(first);
        Ok(Self {
            decoding,
            #[cfg(feature = "oxideav")]
            first,
        })
    }
}

impl Drop for StartupDecode<'_> {
    fn drop(&mut self) {
        self.decoding.fetch_sub(1, Ordering::Relaxed);
    }
}

impl PlaybackLease {
    fn is_usable(&self) -> bool {
        let state = self.0.state.lock().unwrap();
        !state.finished || state.frame.is_some()
    }
}

impl Drop for PlaybackLease {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.finished = true;
        self.0.finished.store(true, Ordering::Relaxed);
        self.0.publish(&state);
        self.0.wake_waiters();
    }
}

fn register_renamed_source(
    key: SourceKey,
    source: &Arc<PlaybackLease>,
) {
    loop {
        let mut sources = SOURCES.lock().unwrap();
        if let Some(current) = sources.get(&key).and_then(Weak::upgrade) {
            if current.0.started.get().is_none() {
                drop(sources);
                current.0.started.wait();
                continue;
            }
            // A reload can register its decoder while the rename is in flight.
            if current.is_usable() {
                return;
            }
        }
        sources.insert(key, Arc::downgrade(source));
        return;
    }
}

fn reject_source_start(
    key: SourceKey,
    source: &Arc<PlaybackLease>,
    previous: Option<Weak<PlaybackLease>>,
) {
    let mut sources = SOURCES.lock().unwrap();
    if sources
        .get(&key)
        .is_some_and(|entry| entry.as_ptr() == Arc::as_ptr(source))
    {
        if let Some(previous) = previous.filter(|entry| entry.strong_count() != 0) {
            sources.insert(key, previous);
        } else {
            sources.remove(&key);
        }
    }
    source.0.started.set(false).expect("one startup result");
}

fn open_playback(
    path: &Path,
    reload: bool,
    active: bool,
    first: Option<mpsc::Sender<Arc<BackgroundFrame>>>,
) -> io::Result<(BackgroundPlayback, u64)> {
    use std::hash::DefaultHasher;
    use std::hash::Hash;
    use std::hash::Hasher;

    let (key, file) = open_source_file(path)?;
    let mut hash = DefaultHasher::new();
    key.hash(&mut hash);
    let fingerprint = hash.finish();
    let (source, previous, preview) = loop {
        let mut sources = SOURCES.lock().unwrap();
        sources.retain(|_, source| source.strong_count() != 0);
        if let Some(current) = sources.get(&key).and_then(Weak::upgrade) {
            if current.0.started.get().is_none() {
                // Pending replacements must settle in order so a failed
                // reload can restore the last usable generation.
                drop(sources);
                current.0.started.wait();
                continue;
            }
            if !reload && current.is_usable() {
                drop(sources);
                return Ok((BackgroundPlayback::new(current, active), fingerprint));
            }
        }
        let preview = first
            .map(|first| StartupDecode::begin(&STARTUP_DECODES, first))
            .transpose()?;
        let source = Arc::new(PlaybackLease(Arc::new(SharedFrames::default())));
        let previous = sources.insert(key.clone(), Arc::downgrade(&source));
        break (source, previous, preview);
    };

    let playback = BackgroundPlayback::new(source.clone(), active);
    let worker = PlaybackLease(source.0.clone());
    let path = key.path.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("bg-decoder".into())
        .spawn(move || decode_background(worker, file, &path, preview))
    {
        reject_source_start(key, &source, previous);
        return Err(error);
    }
    source.0.started.set(true).expect("one startup result");
    Ok((playback, fingerprint))
}

fn publish_frame(
    shared: &SharedFrames,
    frame: BackgroundFrame,
) -> bool {
    let Some(slot) = wait_for_decode_slot(shared, MAX_AHEAD_FRAMES) else {
        return false;
    };
    publish_slot(shared, slot, frame)
}

fn publish_slot(
    shared: &SharedFrames,
    mut target: WriteSlot<'_>,
    frame: BackgroundFrame,
) -> bool {
    let mut state = shared.state.lock().unwrap();
    loop {
        if state.finished {
            return false;
        }
        if state.frame.is_some() && state.active == 0 {
            state = shared.changed.wait(state).unwrap();
        } else {
            break;
        }
    }
    let now = Instant::now();
    state.present_due(now);
    let scheduled = ScheduledFrame {
        slot: target.index,
        delay: frame.delay,
    };
    target.slot.sequence = state.sequence + state.upcoming.len() as u64 + 1;
    if let Some(existing) = target.slot.frame.as_mut().and_then(Arc::get_mut) {
        *existing = frame;
    } else {
        target.slot.frame = Some(Arc::new(frame));
    }
    drop(target);
    let deadline = state.next_frame_at;
    if deadline.is_none_or(|at| at <= now) {
        // Start a fresh clock on startup or after the decoder fell behind.
        state.present(scheduled, now);
    } else {
        state.upcoming.push(scheduled);
    }
    shared.publish(&state);
    let sequence = state.sequence;
    drop(state);
    if deadline.is_none_or(|at| at <= now) {
        shared.wake_waiters();
    }
    if let Some(at) = deadline.filter(|&at| at < now) {
        log::debug!(
            target: "term41_pacing",
            "background buffer empty sequence={sequence} publish_late_us={}",
            (now - at).as_micros()
        );
    }
    true
}

fn wait_for_decode_slot(
    shared: &SharedFrames,
    capacity: usize,
) -> Option<WriteSlot<'_>> {
    let mut state = shared.state.lock().unwrap();
    while !state.finished {
        if state.active == 0 && state.frame.is_some() {
            // Hold the state lock until wait releases it so the last view
            // cannot finish playback between the test's readiness signal and
            // the wait.
            #[cfg(test)]
            if let Some(paused) = &shared.paused {
                paused.send(()).unwrap();
            }
            state = shared.changed.wait(state).unwrap();
            continue;
        }
        let now = Instant::now();
        let sequence = state.sequence;
        state.present_due(now);
        if state.sequence != sequence {
            // Readers walk the same deadlines in current_at, so removing
            // an elapsed prefix does not change their presentation schedule.
            shared.changed.notify_all();
        }
        if state.upcoming.len() < capacity
            && let Some(slot) = shared.claim(&state, capacity + 2)
        {
            return Some(slot);
        }
        // An owned Arc can be released without notifying the decoder. Retry
        // pinned slots even when the presentation clock has run dry.
        let mut wait = state
            .next_frame_at
            .and_then(|at| at.checked_duration_since(now))
            .unwrap_or(DECODE_RETRY_INTERVAL);
        if state.upcoming.len() < capacity {
            wait = wait.min(Duration::from_millis(2));
        }
        (state, _) = shared.changed.wait_timeout(state, wait).unwrap();
    }
    None
}

fn decode_background(
    worker: PlaybackLease,
    file: File,
    path: &Path,
    preview: Option<StartupDecode<'_>>,
) {
    #[cfg(not(feature = "oxideav"))]
    let _preview = preview;
    let mut bytes = Vec::new();
    let mut input = file.take((MAX_SOURCE_BYTES + 1) as u64);
    let mut chunk = [0; 64 * 1024];
    while !worker.0.finished.load(Ordering::Relaxed) {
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
    if worker.0.finished.load(Ordering::Relaxed) {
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
        let Some(first) = reader.next_into(&mut Vec::new()) else {
            return;
        };
        // The reader produces fixed-size RGBA frames. Reserve at least one
        // slot for large videos, as required by the two-frame startup probe.
        let capacity = (MAX_AHEAD_BYTES / first.pixels.len().max(1)).clamp(1, MAX_AHEAD_FRAMES);
        let second = reader.next_into(&mut Vec::new());
        let first = BackgroundFrame {
            pixels: first.pixels,
            known_opaque: first.known_opaque,
            width,
            height,
            delay: second
                .as_ref()
                .map(|_| first.delay.max(Duration::from_millis(1))),
        };
        if !publish_frame(&worker.0, first) || second.is_none() {
            return;
        }
        if let Some(preview) = preview
            && let Some(frame) = worker.0.read_frame(&worker.0.schedule(), &mut 0)
        {
            let _ = preview.first.send(frame.clone());
        }
        let mut next = second;
        loop {
            let Some(mut target) = wait_for_decode_slot(&worker.0, capacity) else {
                return;
            };
            let recycled = target
                .slot
                .frame
                .as_mut()
                .and_then(Arc::get_mut)
                .map(|frame| std::mem::take(&mut frame.pixels))
                .unwrap_or_default();
            let Some(decoded) = next.take().or_else(|| reader.next_frame_reusing(recycled)) else {
                break;
            };
            let frame = BackgroundFrame {
                pixels: decoded.pixels,
                known_opaque: decoded.known_opaque,
                width,
                height,
                delay: Some(decoded.delay.max(Duration::from_millis(1))),
            };
            if !publish_slot(&worker.0, target, frame) {
                return;
            }
        }
        log::warn!(
            "background image: could not continue decoding {}",
            path.display()
        );
        return;
    }

    let Some((width, height, pixels)) =
        crate::decode_static_rgba(&bytes, DEFAULT_MEDIA_BUDGET_BYTES)
    else {
        log::warn!("background image: could not decode {}", path.display());
        return;
    };
    publish_frame(
        &worker.0,
        BackgroundFrame {
            known_opaque: false,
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

    use utils41::Instant;

    use super::BackgroundFrame;
    use super::BackgroundPlayback;
    use super::DECODE_RETRY_INTERVAL;
    use super::PlaybackLease;
    use super::SharedFrames;
    use super::is_animated_format;
    use super::publish_frame;

    #[test]
    fn pickup_lateness_keeps_counting_past_the_frame_deadline() {
        let start = Instant::now();
        let budget = Duration::from_millis(33);
        let end = start + budget;
        for ms in [0, 12, 33, 98] {
            let elapsed = Duration::from_millis(ms);
            assert_eq!(super::frame_lateness(start + elapsed, end, budget), elapsed);
        }
    }

    #[test]
    fn canceled_preview_receivers_do_not_free_live_decoder_capacity() {
        let decoding = std::sync::atomic::AtomicUsize::new(0);
        let mut opening = (0..super::MAX_STARTUP_DECODES)
            .map(|_| {
                // Only the opening decoder retains its permit.
                let (capture, receiver) = std::sync::mpsc::channel();
                drop(receiver);
                super::StartupDecode::begin(&decoding, capture).unwrap()
            })
            .collect::<Vec<_>>();
        let (capture, _receiver) = std::sync::mpsc::channel();
        assert!(matches!(
            super::StartupDecode::begin(&decoding, capture.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        drop(opening.pop());
        assert!(super::StartupDecode::begin(&decoding, capture).is_ok());
    }

    #[test]
    fn startup_snapshot_does_not_wait_for_the_decoder_or_start_the_clock() {
        let shared = Arc::new(SharedFrames::default());
        let playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), false);
        assert!(playback.snapshot().is_none());
        assert!(publish_frame(
            &shared,
            test_frame(42, Duration::from_millis(1))
        ));
        let state = shared.state.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let frame = playback.snapshot().unwrap();
            sender
                .send((frame.pixels[0], playback.last_sequence()))
                .unwrap();
        });
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            (42, 0)
        );
        assert_eq!(state.active, 0);
        assert!(state.next_frame_at.is_none());
        drop(state);
        reader.join().unwrap();
    }

    #[test]
    fn startup_preview_preserves_aspect_and_limits_the_long_side() {
        let frame = BackgroundFrame {
            known_opaque: false,
            width: 2,
            height: 4,
            pixels: [32, 64, 128, 255].repeat(8),
            delay: Some(Duration::from_millis(1)),
        };
        let preview = frame.preview(2).unwrap();
        assert_eq!((preview.width, preview.height), (1, 2));
        assert_eq!(preview.pixels, [32, 64, 128, 255].repeat(2));
        assert_eq!(preview.delay, None);
    }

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
                        |state| state.upcoming.len() < super::MAX_AHEAD_FRAMES && !state.finished,
                    )
                    .unwrap();
                assert_eq!(state.upcoming.len(), super::MAX_AHEAD_FRAMES);
                let sequence = state.sequence;
                let (state, _) = shared
                    .changed
                    .wait_timeout_while(state, Duration::from_secs(5), |state| {
                        state.sequence == sequence && !state.finished
                    })
                    .unwrap();
                assert!(state.sequence > sequence);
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
    fn replacing_the_staged_file_does_not_save_it_with_the_old_decoder() {
        let dir = std::env::temp_dir().join(format!(
            "term41-replaced-staged-wallpaper-{}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let staging = dir.join("staged.image");
        let replacement = dir.join("replacement.image");
        let saved = dir.join("saved.image");
        let write_png = |path: &Path, pixels: [u8; 4]| {
            let mut encoder = png::Encoder::new(std::fs::File::create(path).unwrap(), 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&pixels)
                .unwrap();
        };
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        write_png(&staging, red);
        let mut old_playback = BackgroundPlayback::open(&staging).unwrap();
        assert_eq!(old_playback.first_frame().unwrap().pixels, red);
        write_png(&replacement, green);
        std::fs::rename(replacement, &staging).unwrap();

        assert!(old_playback.rename_source(&staging, &saved).is_err());
        assert!(!saved.exists());

        let mut playback = BackgroundPlayback::open(&staging).unwrap();
        assert_eq!(playback.first_frame().unwrap().pixels, green);
        playback.rename_source(&staging, &saved).unwrap();
        let mut reopened = BackgroundPlayback::open(&saved).unwrap();
        assert!(reopened.shares_source(&playback.source()));
        assert_eq!(reopened.first_frame().unwrap().pixels, green);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn registering_a_saved_source_keeps_a_concurrent_reload() {
        let dir = std::env::temp_dir().join(format!(
            "term41-wallpaper-reloaded-during-save-{}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let staging = dir.join("staged.png");
        let saved = dir.join("saved.png");
        std::fs::write(&staging, include_bytes!("../../../resources/icon.png")).unwrap();
        let mut staged = BackgroundPlayback::open(&staging).unwrap();
        assert!(staged.first_frame().is_some());

        std::fs::rename(&staging, &saved).unwrap();
        let mut latest = BackgroundPlayback::reload(&saved).unwrap();
        assert!(latest.first_frame().is_some());
        let (key, _) = super::open_source_file(&saved).unwrap();
        super::register_renamed_source(key, &staged.source);

        let reopened = BackgroundPlayback::open(&saved).unwrap();
        assert!(reopened.shares_source(&latest.source()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_worker_start_restores_the_previous_source_for_an_opener() {
        let path = std::env::temp_dir().join(format!(
            "term41-wallpaper-worker-start-failure-{}.png",
            std::process::id()
        ));
        std::fs::write(&path, include_bytes!("../../../resources/icon.png")).unwrap();
        let mut previous = BackgroundPlayback::open(&path).unwrap();
        assert!(previous.first_frame().is_some());
        let (key, _) = super::open_source_file(&path).unwrap();
        let pending = Arc::new(PlaybackLease(Arc::new(SharedFrames::default())));
        let replaced = super::SOURCES
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::downgrade(&pending));

        let opener = std::thread::spawn({
            let path = path.clone();
            move || BackgroundPlayback::open(&path).unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&pending) == 1 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let opener_joined_pending = Arc::strong_count(&pending) > 1;
        super::reject_source_start(key, &pending, replaced);
        let reopened = opener.join().unwrap();
        assert!(opener_joined_pending);
        assert!(reopened.shares_source(&previous.source()));
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_staging_symlink_does_not_replace_the_saved_wallpaper() {
        let dir = std::env::temp_dir().join(format!(
            "term41-staged-wallpaper-symlink-{}",
            std::process::id()
        ));
        let staging_dir = dir.join("staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging = staging_dir.join("staged.image");
        let target = staging_dir.join("source.png");
        let saved = dir.join("saved.image");
        let bytes = include_bytes!("../../../resources/icon.png");
        std::fs::write(&target, bytes).unwrap();
        std::os::unix::fs::symlink("source.png", &staging).unwrap();
        std::fs::write(&saved, b"existing wallpaper").unwrap();
        let mut playback = BackgroundPlayback::open(&staging).unwrap();
        assert!(playback.first_frame().is_some());

        assert_eq!(
            playback.rename_source(&staging, &saved).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(saved.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read(&saved).unwrap(), b"existing wallpaper");
        assert_eq!(staging.read_link().unwrap(), Path::new("source.png"));
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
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
    fn first_frame_keeps_returning_the_current_static_frame() {
        let shared = Arc::new(SharedFrames::default());
        let worker = PlaybackLease(shared.clone());
        let mut playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared)), true);
        assert!(publish_frame(
            &worker.0,
            BackgroundFrame {
                delay: None,
                ..test_frame(42, Duration::ZERO)
            }
        ));
        drop(worker);

        let first = playback.first_frame().unwrap();
        assert!(Arc::ptr_eq(&first, &playback.first_frame().unwrap()));
        let next = playback
            .first_frame_until_canceled(&AtomicBool::new(false))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &next));
        assert!(
            playback
                .first_frame_until_canceled(&AtomicBool::new(true))
                .is_none()
        );
        assert_eq!(playback.last_sequence(), 1);
        assert!(playback.advance().is_none());
        assert!(playback.next_frame_in().is_none());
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
                known_opaque: false,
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
    fn recovery_wakes_each_starved_view_once_and_keeps_buffered_frames_on_schedule() {
        let shared = Arc::new(SharedFrames::default());
        let source = Arc::new(PlaybackLease(shared.clone()));
        let mut view = BackgroundPlayback::new(source, true);
        assert!(publish_frame(&shared, test_frame(10, Duration::ZERO)));
        view.advance().unwrap();
        let mut hidden = view.clone();
        hidden.next_frame_or_wake();
        hidden.set_active(false);
        assert!(shared.waiters.lock().unwrap().is_empty());

        let ready = Barrier::new(3);
        std::thread::scope(|scope| {
            let workers = [view.clone(), view.clone()].map(|mut window| {
                let ready = &ready;
                scope.spawn(move || {
                    for _ in 0..2 {
                        assert_eq!(window.next_frame_or_wake(), Some(DECODE_RETRY_INTERVAL));
                    }
                    ready.wait();
                    let start = Instant::now();
                    while window.next_frame_in() != Some(Duration::ZERO) {
                        std::thread::park_timeout(Duration::from_secs(5));
                        assert!(start.elapsed() < Duration::from_secs(5));
                    }
                    assert_eq!(window.advance().unwrap().pixels[0], 20);
                    assert!(window.next_frame_or_wake().unwrap() > Duration::ZERO);
                })
            });
            ready.wait();
            assert_eq!(shared.waiters.lock().unwrap().len(), 2);
            assert!(publish_frame(
                &shared,
                test_frame(20, Duration::from_secs(60))
            ));
            for worker in workers {
                worker.join().unwrap();
            }
        });
        assert!(shared.waiters.lock().unwrap().is_empty());
        assert_eq!(view.next_frame_or_wake(), Some(Duration::ZERO));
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
                    known_opaque: false,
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
        let delay = Duration::from_secs(60);
        assert!(publish_frame(&worker.0, test_frame(120, delay)));
        assert_eq!(playback.first_frame().unwrap().pixels[0], 120);
        assert!(publish_frame(&worker.0, test_frame(240, delay)));
        drop(worker);

        assert!(playback.advance().is_none());
        assert!(playback.next_frame_in().unwrap() > Duration::ZERO);
        let mut state = playback.source.0.state.lock().unwrap();
        state.next_frame_at = Some(Instant::now());
        playback.source.0.publish(&state);
        drop(state);
        assert_eq!(playback.next_frame_in(), Some(Duration::ZERO));
        assert_eq!(playback.advance().unwrap().pixels[0], 240);
        assert!(playback.next_frame_in().is_none());
    }

    #[test]
    fn late_reader_skips_a_retired_slot_during_decode() {
        let shared = Arc::new(SharedFrames::default());
        let mut view = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), true);
        let delay = Duration::from_secs(60);
        assert!(publish_frame(&shared, test_frame(10, delay)));
        assert!(publish_frame(&shared, test_frame(20, delay)));
        let mut state = shared.state.lock().unwrap();
        let retired = state.frame.unwrap().slot;
        state.next_frame_at = Some(Instant::now());
        shared.publish(&state);
        drop(state);

        // Keep the decoder inside the write while the reader still sees
        // the schedule published before the first frame expired.
        let writing = super::wait_for_decode_slot(&shared, 1).unwrap();
        assert_eq!(writing.index, retired);
        assert_eq!(view.next_frame_in(), Some(Duration::ZERO));
        assert_eq!(view.advance_borrowed().unwrap().pixels[0], 20);
        assert!(view.next_frame_in().unwrap() > Duration::ZERO);
        drop(writing);
    }

    #[test]
    fn borrowed_slots_are_skipped_and_stale_schedules_cannot_read_reused_pixels() {
        let shared = Arc::new(SharedFrames::default());
        let source = Arc::new(PlaybackLease(shared.clone()));
        let mut slow = BackgroundPlayback::new(source.clone(), true);
        let mut fast = BackgroundPlayback::new(source, true);
        let publish = |pixel| {
            let slot = super::wait_for_decode_slot(&shared, 1).unwrap();
            assert!(super::publish_slot(
                &shared,
                slot,
                test_frame(pixel, Duration::ZERO)
            ));
        };
        publish(10);
        let pinned = slow.advance_borrowed().unwrap();
        publish(20);
        let stale = shared.schedule();
        let owned = fast.advance().unwrap();
        publish(30);
        assert_eq!(fast.advance().unwrap().pixels[0], 30);
        assert_eq!(pinned.pixels[0], 10);
        assert_eq!(owned.pixels[0], 20);
        // One slot is current and one is borrowed, so recycle the retired
        // slot whose pixels the other reader still owns.
        publish(40);
        assert_eq!(
            shared.schedule().frame.unwrap().slot,
            stale.frame.unwrap().slot
        );
        assert_eq!(pinned.pixels[0], 10);
        drop(pinned);
        let mut seen = 0;
        assert!(shared.read_frame(&stale, &mut seen).is_none());
        assert_eq!(seen, 0);
        assert_eq!(slow.advance_borrowed().unwrap().pixels[0], 40);
        assert_eq!(owned.pixels[0], 20);
    }

    #[test]
    fn two_stalled_subscribers_do_not_block_a_one_frame_decode_ahead() {
        let shared = Arc::new(SharedFrames::default());
        let source = Arc::new(PlaybackLease(shared.clone()));
        let mut first = BackgroundPlayback::new(source.clone(), true);
        let mut second = first.clone();
        let mut active = BackgroundPlayback::new(source, true);
        let delay = Duration::from_secs(60);
        let publish = |pixel| {
            let slot = shared.claim(&shared.state.lock().unwrap(), 3).unwrap();
            assert!(slot.index < 3);
            assert!(super::publish_slot(&shared, slot, test_frame(pixel, delay)));
        };
        let elapse_frame = || {
            let mut state = shared.state.lock().unwrap();
            assert_eq!(state.upcoming.len(), 1);
            state.next_frame_at = Some(Instant::now());
            state.present_due(Instant::now());
            shared.publish(&state);
        };

        publish(10);
        let first_frame = first.advance().unwrap();
        publish(20);
        elapse_frame();
        let second_frame = second.advance().unwrap();
        let mut active_frame = active.advance().unwrap();
        for pixel in [30, 40, 50, 60] {
            publish(pixel);
            elapse_frame();
            assert_eq!(active_frame.pixels[0], pixel - 10);
            active_frame = active.advance().unwrap();
            assert_eq!(active_frame.pixels[0], pixel);
        }
        assert_eq!(first_frame.pixels[0], 10);
        assert_eq!(second_frame.pixels[0], 20);
    }

    #[test]
    fn windows_can_read_due_frames_while_the_decoder_holds_the_lock() {
        let shared = Arc::new(SharedFrames::default());
        let source = Arc::new(PlaybackLease(shared.clone()));
        let mut views = (0..8)
            .map(|_| BackgroundPlayback::new(source.clone(), true))
            .collect::<Vec<_>>();
        let delay = Duration::from_secs(60);
        assert!(publish_frame(&shared, test_frame(10, delay)));
        assert!(publish_frame(&shared, test_frame(20, delay)));
        for view in &mut views {
            assert_eq!(view.first_frame().unwrap().pixels[0], 10);
        }

        let mut state = shared.state.lock().unwrap();
        state.next_frame_at = Some(Instant::now());
        shared.publish(&state);
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for view in &mut views {
                let send = send.clone();
                scope.spawn(move || {
                    assert_eq!(view.next_frame_in(), Some(Duration::ZERO));
                    let frame = view.advance().unwrap();
                    assert!(view.advance().is_none());
                    send.send(frame).unwrap();
                });
            }
            drop(send);
            let frames = (0..8)
                .map(|_| receive.recv_timeout(Duration::from_secs(5)))
                .collect::<Result<Vec<_>, _>>();
            drop(state);
            let frames = frames.unwrap();
            assert_eq!(frames[0].pixels[0], 20);
            assert!(frames.iter().all(|frame| Arc::ptr_eq(frame, &frames[0])));
        });
    }

    #[test]
    fn late_redraw_skips_buffered_frames_without_shifting_the_clock() {
        let shared = Arc::new(SharedFrames::default());
        let mut playback = BackgroundPlayback::new(Arc::new(PlaybackLease(shared.clone())), true);
        for pixel in [10, 20, 30, 40] {
            assert!(publish_frame(
                &shared,
                test_frame(pixel, Duration::from_secs(pixel.into()))
            ));
        }
        assert_eq!(playback.first_frame().unwrap().pixels[0], 10);
        let mut state = shared.state.lock().unwrap();
        let first_deadline = state.next_frame_at.unwrap();
        state.present_due(first_deadline + Duration::from_secs(25));
        shared.publish(&state);
        assert_eq!(
            state.next_frame_at,
            Some(first_deadline + Duration::from_secs(50))
        );
        drop(state);
        assert_eq!(playback.advance().unwrap().pixels[0], 30);
        assert!(playback.advance().is_none());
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
        std::fs::write(&file, include_bytes!("../../tests/fixtures/vp8-25fps.webm")).unwrap();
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
        let (paused, waiting) = std::sync::mpsc::channel();
        let shared = Arc::new(SharedFrames {
            paused: Some(paused),
            ..Default::default()
        });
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
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(view);
        assert!(!finished.recv_timeout(Duration::from_secs(5)).unwrap());
        thread.join().unwrap();
    }

    fn test_frame(
        pixel: u8,
        delay: Duration,
    ) -> BackgroundFrame {
        BackgroundFrame {
            known_opaque: false,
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

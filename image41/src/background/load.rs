use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;
use std::time::Duration;

use runtime41::BoundedSlots;
use runtime41::SlotPermit;

use super::BackgroundFrame;
use super::BackgroundPlayback;

static WALLPAPER_LOADS: BoundedSlots = BoundedSlots::new(8);
const SLOT_RETRY: Duration = Duration::from_millis(25);

pub struct LoadedBackground {
    pub playback: BackgroundPlayback,
    pub first: Arc<BackgroundFrame>,
}

pub struct BackgroundLoad {
    pub path: PathBuf,
    pub opacity: f32,
    pub replace: bool,
    state: LoadState,
    canceled: Arc<AtomicBool>,
}

enum LoadState {
    Waiting(Option<BackgroundPlayback>),
    Running(mpsc::Receiver<io::Result<LoadedBackground>>),
}

struct LoadWorker {
    slot: Option<SlotPermit<'static>>,
    waiter: Thread,
    sender: Option<mpsc::SyncSender<io::Result<LoadedBackground>>>,
}

impl Drop for LoadWorker {
    fn drop(&mut self) {
        drop(self.sender.take());
        drop(self.slot.take());
        self.waiter.unpark();
    }
}

impl BackgroundLoad {
    pub fn new(
        path: PathBuf,
        opacity: f32,
        replace: bool,
        playback: Option<BackgroundPlayback>,
    ) -> Self {
        Self {
            path,
            opacity,
            replace,
            state: LoadState::Waiting(playback),
            canceled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Retry when all slots are occupied. Once running, the worker wakes the
    /// polling thread on completion.
    pub fn retry_wait(&self) -> Option<Duration> {
        matches!(self.state, LoadState::Waiting(_)).then_some(SLOT_RETRY)
    }

    pub fn poll(&mut self) -> Option<io::Result<LoadedBackground>> {
        if let LoadState::Waiting(playback) = &mut self.state {
            let slot = WALLPAPER_LOADS.try_acquire()?;
            let (sender, result) = mpsc::sync_channel(1);
            let worker = LoadWorker {
                slot: Some(slot),
                waiter: std::thread::current(),
                sender: Some(sender),
            };
            let path = self.path.clone();
            let replace = self.replace;
            let playback = playback.take();
            let canceled = self.canceled.clone();
            if let Err(error) = runtime41::spawn_blocking(move || {
                let mut worker = worker;
                let result = open_background(path, replace, playback, &canceled);
                if let Some(sender) = worker.sender.take() {
                    let _ = sender.send(result);
                }
            }) {
                return Some(Err(error));
            }
            self.state = LoadState::Running(result);
        }

        let LoadState::Running(result) = &self.state else {
            return None;
        };
        match result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(io::Error::other("wallpaper worker stopped")))
            }
        }
    }
}

impl Drop for BackgroundLoad {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
    }
}

fn open_background(
    path: PathBuf,
    replace: bool,
    playback: Option<BackgroundPlayback>,
    canceled: &AtomicBool,
) -> io::Result<LoadedBackground> {
    if canceled.load(Ordering::Acquire) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let mut playback = match playback {
        Some(playback) => playback,
        None => BackgroundPlayback::open_with_activity(&path, replace, false)?,
    };
    let first = playback
        .first_frame_until_canceled(canceled)
        .ok_or_else(|| io::Error::other("wallpaper has no decoded frame"))?;
    Ok(LoadedBackground { playback, first })
}

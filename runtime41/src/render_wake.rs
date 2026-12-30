use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::thread::Thread;

/// Window, terminal, and script notifications can share a park token with a
/// swapchain completion. Remember redraws separately so neither wake is lost.
#[derive(Default)]
pub struct RenderWake {
    thread: Arc<OnceLock<Thread>>,
    notifier: Option<Arc<dyn Fn() + Send + Sync>>,
    redraw: AtomicU8,
}

impl fmt::Debug for RenderWake {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("RenderWake")
            .field("thread", &self.thread)
            .field("has_notifier", &self.notifier.is_some())
            .field("redraw", &self.redraw)
            .finish()
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redraw {
    None = 0,
    Snapshot = 1,
    Immediate = 2,
}

impl RenderWake {
    /// Create a wake that invokes `notifier` whenever pending work transitions
    /// from idle (`Redraw::None`) to pending. Consumers woken by `notifier`
    /// must drain state with `take_request` or `take_redraw` so later wakes
    /// trigger a fresh notification.
    pub fn with_notifier(notifier: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            thread: Arc::default(),
            notifier: Some(notifier),
            redraw: AtomicU8::new(Redraw::None as u8),
        }
    }

    pub fn set(
        &self,
        thread: Thread,
    ) -> Result<(), Thread> {
        self.thread.set(thread)
    }

    pub fn thread_handle(&self) -> &Arc<OnceLock<Thread>> {
        &self.thread
    }

    pub fn notify(&self) {
        self.request(Redraw::Immediate);
    }

    pub fn notify_snapshot(&self) {
        self.request(Redraw::Snapshot);
    }

    fn request(
        &self,
        reason: Redraw,
    ) {
        // A publication must never downgrade an input or lifecycle wake.
        let previous = self.redraw.fetch_max(reason as u8, Ordering::Release);
        if previous == Redraw::None as u8
            && let Some(notifier) = &self.notifier
        {
            notifier();
        }
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }

    pub fn take_request(&self) -> Redraw {
        match self.redraw.swap(Redraw::None as u8, Ordering::AcqRel) {
            n if n == Redraw::None as u8 => Redraw::None,
            n if n == Redraw::Snapshot as u8 => Redraw::Snapshot,
            n if n == Redraw::Immediate as u8 => Redraw::Immediate,
            _ => unreachable!("only Redraw values are stored"),
        }
    }

    pub fn take_redraw(&self) -> bool {
        self.take_request() != Redraw::None
    }

    pub fn redraw_requested(&self) -> bool {
        self.redraw.load(Ordering::Acquire) != Redraw::None as u8
    }
}

#[test]
fn notifications_request_an_immediate_redraw() {
    let wake = RenderWake::default();
    wake.notify();
    assert_eq!(wake.take_request(), Redraw::Immediate);
}

#[test]
fn input_and_lifecycle_wakes_survive_snapshot_bursts_in_either_order() {
    let wake = RenderWake::default();
    wake.notify_snapshot();
    wake.notify_snapshot();
    assert_eq!(wake.take_request(), Redraw::Snapshot);
    wake.notify();
    wake.notify_snapshot();
    assert_eq!(wake.take_request(), Redraw::Immediate);
    wake.notify_snapshot();
    wake.notify();
    assert_eq!(wake.take_request(), Redraw::Immediate);
    assert_eq!(wake.take_request(), Redraw::None);
}

#[test]
fn notifier_coalesces_bursts_until_request_is_taken() {
    use std::sync::atomic::AtomicUsize;

    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = wakes.clone();
    let wake = RenderWake::with_notifier(Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    }));

    wake.notify_snapshot();
    wake.notify_snapshot();
    wake.notify();
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    assert_eq!(wake.take_request(), Redraw::Immediate);

    wake.notify_snapshot();
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    assert_eq!(wake.take_request(), Redraw::Snapshot);
    assert_eq!(wake.take_request(), Redraw::None);
}

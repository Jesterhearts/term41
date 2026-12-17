#[doc(hidden)]
pub mod scripting;

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::Thread;

/// Window, terminal, and script notifications can share a park token with a
/// swapchain completion. Remember redraws separately so neither wake is lost.
#[doc(hidden)]
#[derive(Default, Debug)]
pub struct RenderWake {
    thread: Arc<OnceLock<Thread>>,
    redraw: AtomicBool,
}

impl RenderWake {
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
        self.redraw.store(true, Ordering::Release);
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }

    pub fn take_redraw(&self) -> bool {
        self.redraw.swap(false, Ordering::AcqRel)
    }

    pub fn redraw_requested(&self) -> bool {
        self.redraw.load(Ordering::Acquire)
    }
}

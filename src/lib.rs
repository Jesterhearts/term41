use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::thread::Thread;

#[doc(hidden)]
pub use scripting41 as scripting;

pub mod cli {
    use std::ffi::OsStr;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum FirstArg {
        Help,
        Version,
        ClipboardWorker,
        ScriptWorker,
        CommandString,
        Other,
    }

    impl FirstArg {
        pub fn classify(arg: Option<&OsStr>) -> Self {
            match arg.and_then(OsStr::to_str) {
                Some("--help" | "-h") => Self::Help,
                Some("--version" | "-V") => Self::Version,
                Some(clip41::WORKER_ARG) => Self::ClipboardWorker,
                Some(scripting41::WORKER_ARG) => Self::ScriptWorker,
                Some("--cmd") => Self::CommandString,
                _ => Self::Other,
            }
        }

        pub fn opens_window(self) -> bool {
            matches!(self, Self::CommandString | Self::Other)
        }
    }
}

/// Window, terminal, and script notifications can share a park token with a
/// swapchain completion. Remember redraws separately so neither wake is lost.
#[doc(hidden)]
#[derive(Default, Debug)]
pub struct RenderWake {
    thread: Arc<OnceLock<Thread>>,
    redraw: AtomicU8,
}

#[doc(hidden)]
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redraw {
    None = 0,
    Snapshot = 1,
    Immediate = 2,
}

impl scripting::ScriptWake for RenderWake {
    fn notify(&self) {
        RenderWake::notify(self);
    }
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
        self.redraw.fetch_max(reason as u8, Ordering::Release);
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
fn script_notifications_request_an_immediate_redraw() {
    let wake = RenderWake::default();
    scripting::ScriptWake::notify(&wake);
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

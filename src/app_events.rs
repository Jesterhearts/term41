//! Addresses and messages shared by the event loop and its workers.

#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU8;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::time::Duration;
use std::time::Instant;

use renderer41::TabId;
use view41::ViewId;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use crate::instance::LaunchId;
use crate::instance::ShellLaunch;
use crate::session::LaunchFailure;
use crate::session::TabDestination;
use crate::session::{
    self,
};
use crate::window_host::TabMessage;
use crate::window_host::WindowMessage;
use crate::workspace::WorkspaceRestoreTarget;
use crate::workspace::WorkspaceSlot;

mod launch;
pub(crate) use launch::*;

pub(crate) enum AppEvent {
    #[cfg(target_os = "macos")]
    QuitRequested,
    Launch(LaunchId, ShellLaunch),
    LaunchPrepared(
        WindowPreparation,
        Instant,
        Result<Box<PreparedWindow>, LaunchFailure>,
    ),
    SessionPrepared(WindowAddress, Result<Box<SpawnedSession>, LaunchFailure>),
    Window(WindowAddress, WindowMessage),
    WindowLifecycle(WindowAddress, WindowLifecycleEvent),
    Tab(ViewId, TabMessage),
    ConfigChanged(config41::ConfigChange),
    StartupWallpaperReady,
    HistoryChanged,
    #[cfg(target_os = "linux")]
    X11OutputStarted,
    PastedBackgroundDiscovered,
    PastedBackgroundCleared(u64),
    LogToast,
    WorkspaceSaved(WindowAddress, Result<String, String>),
    WorkspaceDeleted(WindowAddress, Result<String, String>),
}

/// Events addressed to the application that affect a window's lifecycle or tab
/// ownership.
pub(crate) enum WindowLifecycleEvent {
    QuitApplication,
    LaunchPresented,
    OpenWindow(session::SessionLaunch),
    MoveTab(TabId, TabDestination),
    DropTab(TabId, (f64, f64)),
    PickTabDestination(TabId),
    SaveWorkspaceLayout(WorkspaceSlot),
    RestoreWorkspaceLayout(WorkspaceRestoreTarget),
    DeleteWorkspaceLayout(
        WorkspaceSlot,
        Option<crate::workspace::WorkspaceSlotRevision>,
    ),
    CloseWindow(Result<(), &'static str>),
    #[cfg(feature = "hardware-accelerated")]
    GpuPresenterStopped(Result<(), &'static str>),
    QuitWindowCanceled,
    QuitWindowApproved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct WindowAddress {
    pub(crate) id: WindowId,
    // A queued timer or worker reply can outlive a window and its native ID.
    pub(crate) generation: u64,
}

#[derive(Clone)]
pub(crate) struct WindowProxy {
    pub(crate) address: WindowAddress,
    pub(crate) proxy: WindowEventSender,
}

#[derive(Clone)]
pub(crate) enum WindowEventSender {
    Native {
        proxy: EventLoopProxy<AppEvent>,
        #[cfg(target_os = "linux")]
        output: Option<Arc<X11Output>>,
    },
    #[cfg(test)]
    Headless(mpsc::Sender<AppEvent>),
}

// Under sustained drawing, X11 key events can sit in the client queue
// until winit runs again. Bound that wait only during output bursts.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct X11Output(AtomicU8);

#[cfg(target_os = "linux")]
impl X11Output {
    const ARMED: u8 = 1;
    const DIRTY: u8 = 2;
    const IDLE: u8 = 0;

    fn note_output(&self) -> bool {
        let mut state = self.0.load(Ordering::Relaxed);
        while state != Self::DIRTY {
            match self
                .0
                .compare_exchange(state, Self::DIRTY, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return state == Self::IDLE,
                Err(current) => state = current,
            }
        }
        false
    }

    pub(crate) fn next_check(
        &self,
        deadline: &mut Option<Instant>,
        now: Instant,
    ) -> Option<Instant> {
        loop {
            match self.0.load(Ordering::Relaxed) {
                Self::IDLE => return None,
                Self::DIRTY => {
                    self.0.store(Self::ARMED, Ordering::Relaxed);
                    *deadline = Some(now + Duration::from_millis(16));
                }
                _ => {}
            }
            if let Some(end) = *deadline
                && now < end
            {
                return Some(end.min(now + Duration::from_millis(3)));
            }
            // A chunk can arrive just as the deadline expires. Check again
            // if the reader marked it dirty while we tried to go idle.
            if self
                .0
                .compare_exchange(
                    Self::ARMED,
                    Self::IDLE,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                *deadline = None;
                return None;
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn x11_output_wakes_once_per_burst_and_stops_when_idle() {
    let output = X11Output::default();
    let mut deadline = None;
    let now = Instant::now();
    let at = |ms| now + Duration::from_millis(ms);
    assert_eq!(output.next_check(&mut deadline, now), None);
    assert!(output.note_output());
    assert!(!output.note_output());
    assert_eq!(output.next_check(&mut deadline, now), Some(at(3)));
    assert!(!output.note_output());
    assert_eq!(output.next_check(&mut deadline, at(17)), Some(at(20)));
    assert_eq!(output.next_check(&mut deadline, at(33)), None);
    assert!(output.note_output());
}

impl WindowProxy {
    #[cfg(test)]
    pub(crate) fn headless(sender: mpsc::Sender<AppEvent>) -> Self {
        Self {
            address: WindowAddress {
                id: WindowId::dummy(),
                generation: 0,
            },
            proxy: WindowEventSender::Headless(sender),
        }
    }

    pub(crate) fn event_sender(&self) -> WindowEventSender {
        self.proxy.clone()
    }

    pub(crate) fn address(&self) -> WindowAddress {
        self.address
    }

    pub(crate) fn send_event(
        &self,
        message: WindowMessage,
    ) {
        self.proxy.send(AppEvent::Window(self.address, message));
    }

    pub(crate) fn send_lifecycle_event(
        &self,
        event: WindowLifecycleEvent,
    ) {
        self.proxy
            .send(AppEvent::WindowLifecycle(self.address, event));
    }

    pub(crate) fn send_tab_event(
        &self,
        id: ViewId,
        message: TabMessage,
    ) {
        self.proxy.send(AppEvent::Tab(id, message));
    }

    pub(crate) fn pasted_background_cleared(
        &self,
        generation: u64,
    ) {
        self.proxy
            .send(AppEvent::PastedBackgroundCleared(generation));
    }

    pub(crate) fn history_changed(&self) {
        self.proxy.send(AppEvent::HistoryChanged);
    }

    pub(crate) fn config_changed(
        &self,
        change: config41::ConfigChange,
    ) {
        self.proxy.send(AppEvent::ConfigChanged(change));
    }
}

impl WindowEventSender {
    #[cfg(test)]
    pub(crate) fn discarded_for_test() -> Self {
        Self::Headless(mpsc::channel().0)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn note_output(&self) {
        if let Self::Native {
            output: Some(output),
            ..
        } = self
            && output.note_output()
        {
            self.send(AppEvent::X11OutputStarted);
        }
    }

    pub(crate) fn send(
        &self,
        event: AppEvent,
    ) {
        self.try_send(event);
    }

    pub(crate) fn try_send(
        &self,
        event: AppEvent,
    ) -> bool {
        match self {
            Self::Native { proxy, .. } => proxy.send_event(event).is_ok(),
            #[cfg(test)]
            Self::Headless(sender) => sender.send(event).is_ok(),
        }
    }
}
